//! Provider configuration persistence, status probing, model discovery, onboarding, and MCP management.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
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
use nmd_runtime::host_events::HostEvent;
use nmd_runtime::login_env::LoginShellEnv;
use nmd_runtime::provider_ops::{
    OnboardingHarnessCandidate, detect_onboarding_harnesses as run_detect_onboarding_harnesses,
};
use nmd_runtime::workspace::{
    DiscoveredExternalMcp, McpImportConflictStrategy, McpImportReport, ParsedMcpImport,
    discover_external_mcp_configs, import_mcp_servers_into_db, validate_mcp_http_url,
};
use tokio::net::TcpStream;
use tokio::time::timeout;

use super::{
    McpVerifyOutcome, RuntimeBridge, now_ms, spawn_bg, spawn_tokio_opt, spawn_tokio_or_else,
    spawn_tokio_result,
};

impl RuntimeBridge {
    pub fn upsert_mcp_server(&self, server: &McpServerConfig) {
        let server = server.clone();
        let cipher = Arc::clone(&self.inner.cipher);

        self.inner
            .db
            .write_detached(move |db| db.upsert_mcp_server(&server, &cipher));
    }

    pub fn delete_mcp_server(&self, server_id: &McpServerId) {
        let server_id = server_id.clone();

        self.inner.db.write_detached(move |db| {
            let _ = db.delete_mcp_server(&server_id)?;

            Ok(())
        });
    }

    pub fn list_always_allowed_mcp_servers(&self) -> Vec<McpServerApproval> {
        self.inner.runtime.list_always_allowed_mcp_servers()
    }

    pub async fn revoke_mcp_server_approval(&self, server_name: &str) -> Result<bool> {
        Ok(self
            .inner
            .runtime
            .revoke_mcp_server_approval(server_name)
            .await?)
    }

    pub async fn clear_all_mcp_server_approvals(&self) -> Result<bool> {
        Ok(self.inner.runtime.clear_all_mcp_server_approvals().await?)
    }

    pub fn discover_external_mcp(
        &self,
        workspace: Option<WorkspaceConfig>,
        cx: &mut App,
        on_result: impl FnOnce(Vec<DiscoveredExternalMcp>, &mut AsyncApp) + 'static,
    ) {
        spawn_bg(
            cx,
            move || {
                let home_dir = nmd_protocol::path::resolve_home_dir();
                let ws_root = workspace
                    .as_ref()
                    .map(|ws| Path::new(ws.root_path.as_str()));
                let ws_id = workspace.as_ref().map(|ws| &ws.id);

                discover_external_mcp_configs(home_dir.as_deref(), ws_root, ws_id, now_ms())
            },
            on_result,
        );
    }

    pub async fn import_mcp_servers(
        &self,
        incoming: ParsedMcpImport,
        strategy: McpImportConflictStrategy,
    ) -> Result<McpImportReport> {
        let cipher = Arc::clone(&self.inner.cipher);

        let report = self
            .inner
            .db
            .write(move |db| Ok(import_mcp_servers_into_db(db, &cipher, incoming, strategy)))
            .await??;

        Ok(report)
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

    pub async fn save_provider(&self, submitted: ProviderConfig) -> Result<ProviderConfig> {
        Ok(self.inner.runtime.save_provider(&submitted).await?)
    }

    pub fn delete_provider(&self, provider_id: &ProviderId, cx: &App) {
        let provider_id_write = provider_id.clone();

        self.inner.db.write_detached(move |db| {
            let _ = db.delete_provider(&provider_id_write)?;

            Ok(())
        });

        self.inner
            .runtime
            .host_events()
            .emit(HostEvent::ProvidersChanged);

        self.invalidate_provider_pools_async(Some(provider_id.clone()), cx);
    }

    pub fn reset_builtin_provider(
        &self,
        provider_id: &ProviderId,
        existing_sort_order: Option<u32>,
        cx: &App,
    ) -> Result<ProviderConfig> {
        let mut template = default_builtin_providers()
            .into_iter()
            .find(|entry| &entry.id == provider_id)
            .with_context(|| format!("built-in provider '{}' not found", provider_id.as_str()))?;

        if let Some(sort_order) = existing_sort_order {
            template.sort_order = sort_order;
        }

        let now = now_ms();
        let pid = provider_id.clone();
        let template_write = template.clone();

        self.inner.db.write_detached(move |db| {
            db.transaction(|tx| {
                let mut record = template_write;

                if existing_sort_order.is_none()
                    && let Some(existing) = tx
                        .read()
                        .list_providers()?
                        .into_iter()
                        .find(|entry| entry.id == pid)
                {
                    record.sort_order = existing.sort_order;
                }

                tx.upsert_provider(&record, now)?;
                tx.delete_provider_secrets(&pid)
            })
        });

        self.inner.runtime.sync_provider_mcp_auto_allow(&template);
        self.inner
            .runtime
            .host_events()
            .emit(HostEvent::ProvidersChanged);
        self.invalidate_provider_pools_async(Some(provider_id.clone()), cx);

        Ok(template)
    }

    pub async fn set_global_env(
        &self,
        submitted: Vec<ProviderEnvVar>,
    ) -> Result<Vec<ProviderEnvVar>> {
        Ok(self.inner.runtime.set_global_env(&submitted).await?)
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

        let db = self.inner.db.clone();
        let cipher = Arc::clone(&self.inner.cipher);

        let tokio_task = gpui_tokio::Tokio::spawn(cx, async move {
            let (providers, secrets_by_provider, global_env, global_secrets) = db
                .read(|db| {
                    let providers = db.list_providers().unwrap_or_default();
                    let global_env = db.get_global_env().unwrap_or_default();
                    let global_secrets = db.list_global_secrets().unwrap_or_default();

                    let mut secrets_by_provider = BTreeMap::new();

                    for provider in &providers {
                        let secrets = db.list_provider_secrets(&provider.id).unwrap_or_default();

                        secrets_by_provider.insert(provider.id.clone(), secrets);
                    }

                    Ok((providers, secrets_by_provider, global_env, global_secrets))
                })
                .await
                .unwrap_or_default();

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

            let env_map = LoginShellEnv::resolve_async().await;
            let cmd = trimmed.to_string();

            let resolved = tokio::task::spawn_blocking(move || {
                LoginShellEnv::resolve_executable(&cmd, &env_map)
            })
            .await
            .ok()
            .flatten();

            if let Some(resolved) = resolved {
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
