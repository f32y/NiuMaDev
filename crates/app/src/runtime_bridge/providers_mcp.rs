//! Provider configuration persistence, status probing, model discovery, onboarding, and MCP management.

use std::collections::BTreeMap;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use gpui::{App, AsyncApp};
use gpui_tokio::Tokio;
use nmd_protocol::id::{McpServerId, ProviderId};
use nmd_protocol::mcp::{McpServerApproval, McpServerConfig, McpTransportConfig};
use nmd_protocol::provider::{
    DiscoveredProviderModel, ProviderConfig, ProviderEnvVar, ProviderStatusSnapshot,
    ProviderStatusState,
};
use nmd_protocol::workspace::WorkspaceConfig;
use nmd_runtime::app_runtime::default_builtin_providers;
use nmd_runtime::login_env::LoginShellEnv;
use nmd_runtime::provider_ops::{
    OnboardingHarnessCandidate, detect_onboarding_harnesses as run_detect_onboarding_harnesses,
    is_provider_runtime_equal, sanitize_endpoint_for_log,
};
use nmd_runtime::workspace::{
    DiscoveredExternalMcp, McpImportConflictStrategy, McpImportReport, ParsedMcpImport,
    discover_external_mcp_configs, import_mcp_servers_into_db, validate_mcp_http_url,
};
use nmd_storage::secret_cipher::{
    PROVIDER_CUSTOM_API_KEY_SECRET_NAME, SecretScope, prepare_custom_api_for_storage,
    prepare_env_vars_for_storage, redact_custom_api_for_client, redact_env_vars_for_client,
};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tracing::debug;

use super::{
    McpVerifyOutcome, RuntimeBridge, now_ms, spawn_tokio_opt, spawn_tokio_or_else,
    spawn_tokio_result,
};

impl RuntimeBridge {
    pub fn upsert_mcp_server(&self, server: &McpServerConfig) -> Result<()> {
        Ok(self
            .inner
            .db
            .lock()
            .upsert_mcp_server(server, &self.inner.cipher)?)
    }

    pub fn delete_mcp_server(&self, server_id: &McpServerId) -> Result<bool> {
        Ok(self.inner.db.lock().delete_mcp_server(server_id)?)
    }

    pub fn list_always_allowed_mcp_servers(&self) -> Vec<McpServerApproval> {
        self.inner.runtime.list_always_allowed_mcp_servers()
    }

    pub fn revoke_mcp_server_approval(&self, server_name: &str) -> Result<bool> {
        Ok(self.inner.runtime.revoke_mcp_server_approval(server_name)?)
    }

    pub fn clear_all_mcp_server_approvals(&self) -> Result<bool> {
        Ok(self.inner.runtime.clear_all_mcp_server_approvals()?)
    }

    pub fn discover_external_mcp(
        &self,
        workspace: Option<&WorkspaceConfig>,
    ) -> Vec<DiscoveredExternalMcp> {
        let home_dir = env::var_os("HOME")
            .or_else(|| env::var_os("USERPROFILE"))
            .map(PathBuf::from);

        let ws_root = workspace.map(|ws| Path::new(ws.root_path.as_str()));
        let ws_id = workspace.map(|ws| &ws.id);

        discover_external_mcp_configs(home_dir.as_deref(), ws_root, ws_id, now_ms())
    }

    pub fn import_mcp_servers(
        &self,
        incoming: ParsedMcpImport,
        strategy: McpImportConflictStrategy,
    ) -> Result<McpImportReport> {
        let db = self.inner.db.lock();

        Ok(import_mcp_servers_into_db(
            &db,
            &self.inner.cipher,
            incoming,
            strategy,
        )?)
    }

    /// Probes an MCP server's executable path or HTTP/SSE socket reachability off the UI thread.
    pub fn verify_mcp_server(
        &self,
        server: McpServerConfig,
        cx: &mut App,
        on_result: impl FnOnce(McpVerifyOutcome, &mut AsyncApp) + 'static,
    ) {
        let tokio_task = Tokio::spawn(cx, async move { probe_mcp_server(&server).await });

        cx.spawn(async move |cx| {
            let outcome = match tokio_task.await {
                Ok(res) => res,
                Err(err) => McpVerifyOutcome {
                    ok: false,
                    detail: format!("Probe failed: {err}"),
                    latency_ms: 0,
                },
            };

            on_result(outcome, cx);
        })
        .detach();
    }

    pub fn save_provider(&self, submitted: &ProviderConfig, cx: &App) -> Result<ProviderConfig> {
        let now = now_ms();

        let (redacted, runtime_changed, prev_models) = {
            let db = self.inner.db.lock();

            let previous = db
                .list_providers()?
                .into_iter()
                .find(|entry| entry.id == submitted.id);

            let existing_secrets = db.list_provider_secrets(&submitted.id)?;

            let mut prepared = prepare_env_vars_for_storage(
                SecretScope::Provider(submitted.id.as_str()),
                &submitted.env,
                &existing_secrets,
                &self.inner.cipher,
            )?;

            let sanitized_api = prepare_custom_api_for_storage(
                SecretScope::Provider(submitted.id.as_str()),
                submitted.options.custom_api(),
                &existing_secrets,
                &mut prepared.encrypted_secrets,
                &self.inner.cipher,
            )?;

            let mut sanitized = submitted.clone();

            sanitized.env = prepared.sanitized_env;

            sanitized.options.set_custom_api(sanitized_api);

            let runtime_changed = previous
                .as_ref()
                .is_none_or(|prev| !is_provider_runtime_equal(prev, &sanitized))
                || prepared.encrypted_secrets != existing_secrets;

            db.upsert_provider(&sanitized, now)?;
            db.replace_provider_secrets(&submitted.id, &prepared.encrypted_secrets, now)?;

            let custom_api_key_submitted = submitted
                .options
                .custom_api()
                .is_some_and(|api| !api.api_key.trim().is_empty());

            let custom_api_key_stored = prepared
                .encrypted_secrets
                .contains_key(PROVIDER_CUSTOM_API_KEY_SECRET_NAME);

            let custom_models: Vec<&str> = sanitized
                .models
                .as_ref()
                .map(|m| m.custom_models.iter().map(|c| c.slug.as_str()).collect())
                .unwrap_or_default();

            let env_keys: Vec<String> = sanitized
                .env
                .iter()
                .filter(|entry| entry.enabled)
                .map(|entry| {
                    if entry.unset == Some(true) {
                        format!("!{}", entry.name)
                    } else {
                        entry.name.clone()
                    }
                })
                .collect();

            debug!(
                provider_id = sanitized.id.as_str(),
                provider_kind = sanitized.kind().as_str(),
                custom_api_endpoint = %sanitize_endpoint_for_log(sanitized.options.custom_api_endpoint()),
                custom_api_key_submitted,
                custom_api_key_stored,
                default_model = ?sanitized.models.as_ref().and_then(|m| m.default_model.as_deref()),
                custom_models = ?custom_models,
                env_keys = ?env_keys,
                runtime_changed,
                "saved provider configuration"
            );

            let prev_models = previous.and_then(|prev| prev.models);

            let mut redacted = sanitized;

            redacted.env = redact_env_vars_for_client(&redacted.env, &prepared.encrypted_secrets);

            let redacted_api = redact_custom_api_for_client(
                redacted.options.custom_api(),
                &prepared.encrypted_secrets,
            );

            redacted.options.set_custom_api(redacted_api);

            (redacted, runtime_changed, prev_models)
        };

        self.inner
            .runtime
            .invalidate_thought_level_memory_on_provider_update(
                &redacted.id,
                prev_models.as_ref(),
                redacted.models.as_ref(),
            );

        self.inner.runtime.sync_provider_mcp_auto_allow(&redacted);

        if runtime_changed {
            self.invalidate_provider_pools_async(Some(redacted.id.clone()), cx);
        }

        Ok(redacted)
    }

    pub fn delete_provider(&self, provider_id: &ProviderId, cx: &App) -> Result<bool> {
        let deleted = {
            let db = self.inner.db.lock();

            if db
                .list_providers()?
                .into_iter()
                .find(|entry| &entry.id == provider_id)
                .is_some_and(|entry| entry.is_builtin)
            {
                bail!("built-in providers cannot be deleted");
            }

            db.delete_provider(provider_id)?
        };

        if deleted {
            self.invalidate_provider_pools_async(Some(provider_id.clone()), cx);
        }

        Ok(deleted)
    }

    pub fn reset_builtin_provider(
        &self,
        provider_id: &ProviderId,
        cx: &App,
    ) -> Result<ProviderConfig> {
        let mut template = default_builtin_providers()
            .into_iter()
            .find(|entry| &entry.id == provider_id)
            .with_context(|| format!("built-in provider '{}' not found", provider_id.as_str()))?;

        let now = now_ms();

        {
            let db = self.inner.db.lock();

            if let Some(existing) = db
                .list_providers()?
                .into_iter()
                .find(|entry| &entry.id == provider_id)
            {
                template.sort_order = existing.sort_order;
            }

            db.upsert_provider(&template, now)?;
            db.delete_provider_secrets(provider_id)?;
        }

        self.inner.runtime.sync_provider_mcp_auto_allow(&template);
        self.invalidate_provider_pools_async(Some(provider_id.clone()), cx);

        Ok(template)
    }

    pub fn set_global_env(
        &self,
        submitted: &[ProviderEnvVar],
        cx: &App,
    ) -> Result<Vec<ProviderEnvVar>> {
        let now = now_ms();

        let redacted = {
            let db = self.inner.db.lock();
            let existing_secrets = db.list_global_secrets()?;

            let prepared = prepare_env_vars_for_storage(
                SecretScope::Global,
                submitted,
                &existing_secrets,
                &self.inner.cipher,
            )?;

            db.set_global_env(&prepared.sanitized_env, now)?;
            db.replace_global_secrets(&prepared.encrypted_secrets, now)?;

            redact_env_vars_for_client(&prepared.sanitized_env, &prepared.encrypted_secrets)
        };

        self.invalidate_provider_pools_async(None, cx);

        Ok(redacted)
    }

    /// Verifies a saved or unsaved provider draft CLI on Tokio and relays the status snapshot.
    pub fn verify_provider_draft(
        &self,
        draft: ProviderConfig,
        cx: &mut App,
        on_result: impl FnOnce(ProviderStatusSnapshot, &mut AsyncApp) + 'static,
    ) {
        let runtime = Arc::clone(&self.inner.runtime);
        let fallback_id = draft.id.clone();

        spawn_tokio_result(
            cx,
            "Verification failed",
            async move {
                runtime
                    .verify_provider_draft(&draft)
                    .await
                    .map_err(|err| format!("Verification failed: {err}"))
            },
            move |outcome, cx| {
                let snapshot = outcome.unwrap_or_else(|err| ProviderStatusSnapshot {
                    provider_id: fallback_id,
                    status: ProviderStatusState::Error,
                    installed: false,
                    resolved_path: None,
                    version: None,
                    checked_at_ms: now_ms(),
                    error: Some(err),
                    discovered_models: None,
                });

                on_result(snapshot, cx);
            },
        );
    }

    #[cfg(test)]
    pub fn set_onboarding_candidates_override(
        &self,
        candidates: Option<Vec<OnboardingHarnessCandidate>>,
    ) {
        *self.inner.onboarding_candidates_override.lock() = candidates;
    }

    /// Concurrently detects all configured providers (ignoring `enabled = false`) plus any
    /// installed unconfigured `ACP_PRESETS` for the onboarding wizard.
    pub fn detect_onboarding_harnesses(
        &self,
        cx: &mut App,
        on_result: impl FnOnce(Vec<OnboardingHarnessCandidate>, &mut AsyncApp) + 'static,
    ) {
        #[cfg(test)]
        if let Some(overridden) = self.inner.onboarding_candidates_override.lock().clone() {
            cx.spawn(async move |cx| {
                on_result(overridden, cx);
            })
            .detach();

            return;
        }

        let db = Arc::clone(&self.inner.db);
        let cipher = Arc::clone(&self.inner.cipher);

        let tokio_task = gpui_tokio::Tokio::spawn(cx, async move {
            let (providers, secrets_by_provider, global_env, global_secrets) = {
                let guard = db.lock();
                let providers = guard.list_providers().unwrap_or_default();
                let global_env = guard.get_global_env().unwrap_or_default();
                let global_secrets = guard.list_global_secrets().unwrap_or_default();

                let mut secrets_by_provider = BTreeMap::new();

                for provider in &providers {
                    let secrets = guard
                        .list_provider_secrets(&provider.id)
                        .unwrap_or_default();

                    secrets_by_provider.insert(provider.id.clone(), secrets);
                }

                (providers, secrets_by_provider, global_env, global_secrets)
            };

            run_detect_onboarding_harnesses(
                providers,
                secrets_by_provider,
                global_env,
                global_secrets,
                cipher,
            )
            .await
        });

        cx.spawn(async move |cx| {
            let candidates = tokio_task.await.unwrap_or_default();

            on_result(candidates, cx);
        })
        .detach();
    }

    /// Probes all configured providers concurrently on Tokio for CLI availability and version.
    pub fn probe_all_providers(
        &self,
        cx: &mut App,
        on_result: impl FnOnce(Vec<ProviderStatusSnapshot>, &mut AsyncApp) + 'static,
    ) {
        let runtime = Arc::clone(&self.inner.runtime);

        spawn_tokio_or_else(
            cx,
            async move { runtime.probe_all_providers().await.unwrap_or_default() },
            Vec::new,
            on_result,
        );
    }

    /// Probes one saved provider on Tokio for CLI availability and version.
    pub fn probe_provider(
        &self,
        provider_id: ProviderId,
        cx: &mut App,
        on_result: impl FnOnce(Option<ProviderStatusSnapshot>, &mut AsyncApp) + 'static,
    ) {
        let runtime = Arc::clone(&self.inner.runtime);

        spawn_tokio_opt(
            cx,
            async move { runtime.probe_provider(&provider_id).await.ok() },
            on_result,
        );
    }

    /// Discovers live models for a provider via the Tokio runtime and caches them in SQLite.
    pub fn refresh_provider_models(
        &self,
        provider_id: ProviderId,
        cx: &mut App,
        on_result: impl FnOnce(Result<Vec<DiscoveredProviderModel>, String>, &mut AsyncApp) + 'static,
    ) {
        let Some(runtime) = self.runtime() else {
            cx.spawn(async move |cx| {
                on_result(Err("Runtime is still starting".to_string()), cx);
            })
            .detach();

            return;
        };

        spawn_tokio_result(
            cx,
            "Model discovery failed",
            async move {
                runtime
                    .refresh_provider_models(&provider_id)
                    .await
                    .map_err(|err| err.to_string())
            },
            on_result,
        );
    }
}

async fn probe_mcp_server(server: &McpServerConfig) -> McpVerifyOutcome {
    let started = Instant::now();

    match &server.transport {
        McpTransportConfig::Stdio { command, .. } => {
            let trimmed = command.trim();

            if trimmed.is_empty() {
                return McpVerifyOutcome {
                    ok: false,
                    detail: "Command is empty".to_string(),
                    latency_ms: started.elapsed().as_millis() as u64,
                };
            }

            let env_map = LoginShellEnv::resolve();

            if let Some(resolved) = LoginShellEnv::resolve_executable(trimmed, &env_map) {
                McpVerifyOutcome {
                    ok: true,
                    detail: resolved.display().to_string(),
                    latency_ms: started.elapsed().as_millis() as u64,
                }
            } else {
                McpVerifyOutcome {
                    ok: false,
                    detail: format!("Executable not found: {trimmed}"),
                    latency_ms: started.elapsed().as_millis() as u64,
                }
            }
        }
        McpTransportConfig::Http { url, .. } | McpTransportConfig::Sse { url, .. } => {
            let valid = match validate_mcp_http_url(url) {
                Ok(u) => u,
                Err(err) => {
                    return McpVerifyOutcome {
                        ok: false,
                        detail: err.user_message(),
                        latency_ms: started.elapsed().as_millis() as u64,
                    };
                }
            };

            let Some(addr) = extract_http_host_port(&valid) else {
                return McpVerifyOutcome {
                    ok: false,
                    detail: format!("Could not resolve host from URL: {valid}"),
                    latency_ms: started.elapsed().as_millis() as u64,
                };
            };

            match timeout(Duration::from_secs(4), TcpStream::connect(&addr)).await {
                Ok(Ok(_stream)) => McpVerifyOutcome {
                    ok: true,
                    detail: format!("Connected to {addr}"),
                    latency_ms: started.elapsed().as_millis() as u64,
                },
                Ok(Err(err)) => McpVerifyOutcome {
                    ok: false,
                    detail: format!("Connection failed ({addr}): {err}"),
                    latency_ms: started.elapsed().as_millis() as u64,
                },
                Err(_) => McpVerifyOutcome {
                    ok: false,
                    detail: format!("Connection timed out ({addr})"),
                    latency_ms: started.elapsed().as_millis() as u64,
                },
            }
        }
    }
}

fn extract_http_host_port(url: &str) -> Option<String> {
    let (default_port, rest) = if let Some(after) = url.strip_prefix("https://") {
        (443_u16, after)
    } else {
        let after = url.strip_prefix("http://")?;

        (80_u16, after)
    };

    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;

    if host_port.is_empty() {
        return None;
    }

    if host_port.starts_with('[') {
        if host_port.contains("]:") {
            Some(host_port.to_string())
        } else {
            Some(format!("{host_port}:{default_port}"))
        }
    } else if host_port.contains(':') {
        Some(host_port.to_string())
    } else {
        Some(format!("{host_port}:{default_port}"))
    }
}
