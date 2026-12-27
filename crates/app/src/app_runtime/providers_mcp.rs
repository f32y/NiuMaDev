//! Provider configuration persistence, status probing, model discovery, onboarding, and MCP management.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use gpui::{App, AsyncApp};
use gpui_tokio::Tokio;
use nmd_base::id::{McpServerId, ProviderId};
use nmd_chat::mcp::{PORT_PLACEHOLDER, SharedMcpStatus, resolve_mcp_executable, uses_managed_port};
use nmd_chat::provider_ops::{
    OnboardingHarnessCandidate, detect_onboarding_harnesses as run_detect_onboarding_harnesses,
};
use nmd_chat::runtime::CommitMode;
use nmd_chat::usage::RefreshTokenUsageOptions;
use nmd_chat::workspace::{
    DiscoveredExternalMcp, McpImportConflictStrategy, McpImportReport, ParsedMcpImport,
    discover_external_mcp_configs, extract_http_host_port, validate_mcp_http_url,
};
use nmd_platform::path::resolve_home_dir;
use nmd_protocol::provider::{ModelDiscoveryOutcome, ProviderStatus, ProviderStatusSnapshot};
use nmd_protocol::quota::ProviderQuotaSnapshot;
use nmd_protocol::token_usage::TokenUsageSnapshot;
use nmd_storage::mcp::{
    McpKeyValueEntry, McpManagedLaunch, McpServerApproval, McpServerConfig, McpSharedIdleShutdown,
    McpTransportConfig,
};
use nmd_storage::provider::{ProviderConfig, ProviderEnvVar};
use nmd_storage::records::WorkspaceConfig;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::timeout;

use super::{AppRuntime, McpVerifyOutcome, bridge_bg, bridge_tokio, bridge_tokio_err, now_ms};

macro_rules! runtime_provider_mcp_ops {
    (
        $(sync $s_fn:ident($($sa:ident: $st:ty),*) -> $sret:ty;)*
        $(fut $f_fn:ident($($fa:ident: $ft:ty),*) -> $fret:ty, $flabel:literal => |$frt:ident| $fbody:expr;)*
    ) => {
        $(
            pub fn $s_fn(&self $(, $sa: $st)*) -> $sret {
                self.inner.chat_runtime.$s_fn($($sa),*)
            }
        )*
        $(
            pub fn $f_fn(
                &self,
                $($fa: $ft,)*
                cx: &App,
            ) -> impl Future<Output = Result<$fret>> + 'static + use<> {
                self.call_runtime(cx, false, $flabel, move |$frt| async move { $fbody })
            }
        )*
    };
}

impl AppRuntime {
    pub fn upsert_mcp_server(&self, server: &McpServerConfig) {
        let _ = self
            .inner
            .chat_runtime
            .commit_mcp_server_upsert(server.clone(), CommitMode::Detached);
    }

    pub fn delete_mcp_server(&self, server_id: &McpServerId) {
        let _ = self
            .inner
            .chat_runtime
            .commit_mcp_server_delete(server_id, CommitMode::Detached);
    }

    pub fn stop_shared_mcp_server(
        &self,
        server_id: McpServerId,
        cx: &App,
    ) -> impl Future<Output = ()> + 'static + use<> {
        let runtime = Arc::clone(&self.inner.chat_runtime);
        let task = Tokio::spawn(cx, async move {
            runtime.stop_shared_mcp_server(&server_id).await;
        });

        async move {
            let _ = task.await;
        }
    }

    pub fn revoke_mcp_server_approval(
        &self,
        server_name: &str,
        cx: &App,
    ) -> impl Future<Output = Result<bool>> + 'static + use<> {
        let server_name = server_name.to_string();

        self.call_runtime(
            cx,
            false,
            "revoke MCP approval task failed",
            move |rt| async move { rt.revoke_mcp_server_approval(&server_name).await },
        )
    }

    pub fn discover_external_mcp(
        &self,
        workspace: Option<WorkspaceConfig>,
        cx: &mut App,
        on_result: impl FnOnce(Vec<DiscoveredExternalMcp>, &mut AsyncApp) + 'static,
    ) {
        let harnesses = Arc::clone(self.harnesses());

        bridge_bg(
            cx,
            async move {
                let home_dir = resolve_home_dir();
                let ws_root = workspace
                    .as_ref()
                    .map(|ws| Path::new(ws.root_path.as_str()));
                let ws_id = workspace.as_ref().map(|ws| &ws.id);

                discover_external_mcp_configs(
                    &harnesses,
                    home_dir.as_deref(),
                    ws_root,
                    ws_id,
                    now_ms(),
                )
            },
            on_result,
        );
    }

    pub async fn import_mcp_servers(
        &self,
        incoming: ParsedMcpImport,
        strategy: McpImportConflictStrategy,
    ) -> Result<McpImportReport> {
        Ok(self
            .inner
            .chat_runtime
            .import_mcp_servers(incoming, strategy)
            .await?)
    }

    /// Probes an MCP server's executable path or HTTP/SSE socket reachability off the UI thread.
    pub fn verify_mcp_server(
        &self,
        server: McpServerConfig,
        cx: &mut App,
        on_result: impl FnOnce(McpVerifyOutcome, &mut AsyncApp) + 'static,
    ) {
        bridge_tokio(
            cx,
            async move {
                match server.transport {
                    McpTransportConfig::Stdio { command, env, .. } => {
                        probe_mcp_stdio(&command, &env).await
                    }
                    McpTransportConfig::Http { url, launch, .. }
                    | McpTransportConfig::Sse { url, launch, .. } => {
                        probe_mcp_http(&url, launch.as_ref()).await
                    }
                }
            },
            |res| {
                res.unwrap_or_else(|err| McpVerifyOutcome {
                    ok: false,
                    detail: format!("Probe failed: {err}"),
                    latency_ms: 0,
                })
            },
            on_result,
        );
    }

    pub fn delete_provider(&self, provider_id: &ProviderId, cx: &App) {
        let _ = self
            .inner
            .chat_runtime
            .commit_provider_delete(provider_id, CommitMode::Detached);
        self.invalidate_provider_pools_async(Some(provider_id.clone()), cx);
    }

    pub fn reset_builtin_provider(
        &self,
        provider_id: &ProviderId,
        existing_sort_order: Option<u32>,
        cx: &App,
    ) -> Result<ProviderConfig> {
        let (template, _commit) = self.inner.chat_runtime.commit_builtin_provider_reset(
            provider_id,
            existing_sort_order,
            CommitMode::Detached,
        )?;

        self.invalidate_provider_pools_async(Some(provider_id.clone()), cx);

        Ok(template)
    }

    /// Verifies a saved or unsaved provider draft CLI on Tokio and relays the status snapshot.
    pub fn verify_provider_draft(
        &self,
        draft: ProviderConfig,
        cx: &mut App,
        on_result: impl FnOnce(ProviderStatusSnapshot, &mut AsyncApp) + 'static,
    ) {
        let runtime = Arc::clone(&self.inner.chat_runtime);
        let fallback_id = draft.id.clone();

        bridge_tokio_err(
            cx,
            async move {
                runtime
                    .verify_provider_draft(&draft)
                    .await
                    .map_err(|err| format!("Verification failed: {err}"))
            },
            |err| format!("Verification failed: {err}"),
            move |outcome, cx| {
                let snapshot = outcome.unwrap_or_else(|err| ProviderStatusSnapshot {
                    provider_id: fallback_id,
                    status: ProviderStatus::Error,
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

    pub fn detect_onboarding_harnesses(
        &self,
        cx: &mut App,
        on_result: impl FnOnce(Vec<OnboardingHarnessCandidate>, &mut AsyncApp) + 'static,
    ) {
        #[cfg(test)]
        if let Some(overridden) = self.inner.onboarding_candidates_override.lock().clone() {
            cx.spawn(async move |cx| on_result(overridden, cx)).detach();
            return;
        }

        let db = self.inner.db.clone();
        let cipher = Arc::clone(&self.inner.cipher);
        let harnesses = Arc::clone(self.harnesses());

        bridge_tokio(
            cx,
            async move {
                let (providers, secrets_by_provider, global_env) = db
                    .read(move |db| {
                        let providers = db.list_providers().unwrap_or_default();
                        let global_env = db.resolve_global_env(&cipher).unwrap_or_default();
                        let mut secrets_by_provider = BTreeMap::new();

                        for provider in &providers {
                            let secrets = db
                                .resolve_provider_secrets(provider, &cipher)
                                .unwrap_or_default();
                            secrets_by_provider.insert(provider.id.clone(), secrets);
                        }

                        Ok((providers, secrets_by_provider, global_env))
                    })
                    .await
                    .unwrap_or_default();

                run_detect_onboarding_harnesses(
                    harnesses,
                    providers,
                    secrets_by_provider,
                    global_env,
                )
                .await
            },
            |res| res.unwrap_or_default(),
            on_result,
        );
    }

    pub fn probe_all_providers(
        &self,
        cx: &mut App,
        on_result: impl FnOnce(Vec<ProviderStatusSnapshot>, &mut AsyncApp) + 'static,
    ) {
        let runtime = Arc::clone(&self.inner.chat_runtime);

        bridge_tokio(
            cx,
            async move { runtime.probe_all_providers().await.unwrap_or_default() },
            |res| res.unwrap_or_default(),
            on_result,
        );
    }

    pub fn probe_provider(
        &self,
        provider_id: ProviderId,
        cx: &mut App,
        on_result: impl FnOnce(Option<ProviderStatusSnapshot>, &mut AsyncApp) + 'static,
    ) {
        let runtime = Arc::clone(&self.inner.chat_runtime);

        bridge_tokio(
            cx,
            async move { runtime.probe_provider(&provider_id).await.ok() },
            |res| res.ok().flatten(),
            on_result,
        );
    }

    pub fn refresh_provider_models(
        &self,
        provider_id: ProviderId,
        cx: &mut App,
        on_result: impl FnOnce(Result<ModelDiscoveryOutcome, String>, &mut AsyncApp) + 'static,
    ) {
        self.bridge_ready_runtime(
            cx,
            "Model discovery failed",
            || Err("Runtime is still starting".to_string()),
            move |rt| async move { rt.refresh_provider_models(&provider_id).await },
            on_result,
        );
    }

    pub fn refresh_provider_models_for_draft(
        &self,
        draft: ProviderConfig,
        cx: &mut App,
        on_result: impl FnOnce(Result<ModelDiscoveryOutcome, String>, &mut AsyncApp) + 'static,
    ) {
        self.bridge_ready_runtime(
            cx,
            "Model discovery failed",
            || Err("Runtime is still starting".to_string()),
            move |rt| async move { rt.refresh_provider_models_for_draft(&draft).await },
            on_result,
        );
    }

    pub fn refresh_provider_quota(
        &self,
        provider_id: Option<ProviderId>,
        force: bool,
        cx: &mut App,
        on_result: impl FnOnce(Result<Vec<ProviderQuotaSnapshot>, String>, &mut AsyncApp) + 'static,
    ) {
        let cached = self.get_provider_quotas();

        self.bridge_ready_runtime(
            cx,
            "Quota refresh failed",
            move || Ok(cached),
            move |rt| async move { rt.refresh_provider_quota(provider_id, force).await },
            on_result,
        );
    }

    pub fn refresh_token_usage(
        &self,
        options: RefreshTokenUsageOptions,
        cx: &mut App,
        on_result: impl FnOnce(Result<TokenUsageSnapshot, String>, &mut AsyncApp) + 'static,
    ) {
        let cached = self.get_token_usage();

        self.bridge_ready_runtime(
            cx,
            "Token usage refresh failed",
            move || Ok(cached),
            move |rt| async move { rt.refresh_token_usage(options).await },
            on_result,
        );
    }

    runtime_provider_mcp_ops! {
        sync shared_mcp_statuses() -> Arc<[SharedMcpStatus]>;
        sync subscribe_shared_mcp_statuses() -> watch::Receiver<Arc<[SharedMcpStatus]>>;
        sync set_mcp_shared_idle_shutdown(policy: McpSharedIdleShutdown) -> ();
        sync always_allowed_mcp_servers() -> Arc<[McpServerApproval]>;
        sync subscribe_mcp_approvals() -> watch::Receiver<Arc<[McpServerApproval]>>;
        sync get_provider_quotas() -> Vec<ProviderQuotaSnapshot>;
        sync subscribe_provider_quotas() -> watch::Receiver<Vec<ProviderQuotaSnapshot>>;
        sync get_token_usage() -> TokenUsageSnapshot;
        sync subscribe_token_usage() -> watch::Receiver<TokenUsageSnapshot>;

        fut start_shared_mcp_server(server: McpServerConfig, cwd: Option<PathBuf>) -> SharedMcpStatus, "start shared MCP task failed" => |rt| rt.start_shared_mcp_server(server, cwd).await;
        fut restart_shared_mcp_server(server: McpServerConfig, cwd: Option<PathBuf>) -> SharedMcpStatus, "restart shared MCP task failed" => |rt| rt.restart_shared_mcp_server(server, cwd).await;
        fut clear_all_mcp_server_approvals() -> bool, "clear MCP approvals task failed" => |rt| rt.clear_all_mcp_server_approvals().await;
        fut save_provider(submitted: ProviderConfig) -> ProviderConfig, "Save provider task failed" => |rt| rt.save_provider(&submitted).await;
        fut save_providers_batch(submitted: Vec<ProviderConfig>) -> Vec<ProviderConfig>, "Batch save providers task failed" => |rt| rt.save_providers_batch(&submitted).await;
        fut set_global_env(submitted: Vec<ProviderEnvVar>) -> Vec<ProviderEnvVar>, "Save global env task failed" => |rt| rt.set_global_env(&submitted).await;
    }
}

fn verify_outcome(ok: bool, detail: impl Into<String>, started: Instant) -> McpVerifyOutcome {
    McpVerifyOutcome {
        ok,
        detail: detail.into(),
        latency_ms: started.elapsed().as_millis() as u64,
    }
}

async fn probe_mcp_stdio(command: &str, env_entries: &[McpKeyValueEntry]) -> McpVerifyOutcome {
    let started = Instant::now();
    let trimmed = command.trim();

    if trimmed.is_empty() {
        return verify_outcome(false, "Command is empty", started);
    }

    match resolve_mcp_executable(trimmed, env_entries).await {
        Some(resolved) => verify_outcome(true, resolved.display().to_string(), started),
        None => verify_outcome(false, format!("Executable not found: {trimmed}"), started),
    }
}

async fn probe_mcp_http(url: &str, launch: Option<&McpManagedLaunch>) -> McpVerifyOutcome {
    let started = Instant::now();

    let valid = match validate_mcp_http_url(url) {
        Ok(u) => u,
        Err(err) => return verify_outcome(false, err.user_message(), started),
    };

    if uses_managed_port(&valid, launch) {
        return match launch {
            Some(cfg) => probe_mcp_stdio(&cfg.command, &cfg.env).await,
            None => verify_outcome(
                false,
                format!("Dynamic {PORT_PLACEHOLDER} URL requires enabling managed process launch"),
                started,
            ),
        };
    }

    let Some(addr) = extract_http_host_port(&valid) else {
        return verify_outcome(
            false,
            format!("Could not resolve host from URL: {valid}"),
            started,
        );
    };

    let failure_msg = match timeout(Duration::from_secs(4), TcpStream::connect(&addr)).await {
        Ok(Ok(_stream)) => return verify_outcome(true, format!("Connected to {addr}"), started),
        Ok(Err(err)) => format!("Connection failed ({addr}): {err}"),
        Err(_) => format!("Connection timed out ({addr})"),
    };

    match launch {
        Some(cfg) => probe_mcp_stdio(&cfg.command, &cfg.env).await,
        None => verify_outcome(false, failure_msg, started),
    }
}
