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
use nmd_chat::mcp::SharedMcpStatus;
use nmd_chat::provider_ops::{
    OnboardingHarnessCandidate, detect_onboarding_harnesses as run_detect_onboarding_harnesses,
};
use nmd_chat::usage::RefreshTokenUsageOptions;
use nmd_chat::workspace::{
    DiscoveredExternalMcp, McpImportConflictStrategy, McpImportReport, ParsedMcpImport,
    discover_external_mcp_configs, extract_http_host_port, validate_mcp_http_url,
};
use nmd_platform::login_env::LoginShellEnv;
use nmd_platform::path::resolve_home_dir;
use nmd_protocol::provider::{ModelDiscoveryOutcome, ProviderStatus, ProviderStatusSnapshot};
use nmd_protocol::quota::ProviderQuotaSnapshot;
use nmd_protocol::token_usage::TokenUsageSnapshot;
use nmd_storage::mcp::{
    McpManagedLaunch, McpServerApproval, McpServerConfig, McpSharedIdleShutdown, McpTransportConfig,
};
use nmd_storage::provider::{ProviderConfig, ProviderEnvVar};
use nmd_storage::records::WorkspaceConfig;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::timeout;

use super::{
    AppRuntime, McpVerifyOutcome, call_tokio_unit, now_ms, spawn_bg, spawn_tokio_opt,
    spawn_tokio_or_else, spawn_tokio_result,
};

impl AppRuntime {
    pub fn upsert_mcp_server(&self, server: &McpServerConfig) {
        self.inner
            .chat_runtime
            .upsert_mcp_server_detached(server.clone());
    }

    pub fn delete_mcp_server(&self, server_id: &McpServerId) {
        self.inner
            .chat_runtime
            .delete_mcp_server_detached(server_id);
    }

    /// Lock-free snapshot of runtime status for managed/shared MCP servers.
    pub fn shared_mcp_statuses(&self) -> Arc<[SharedMcpStatus]> {
        self.inner.chat_runtime.shared_mcp_statuses()
    }

    /// Lock-free subscription to managed/shared MCP server status updates.
    pub fn subscribe_shared_mcp_statuses(&self) -> watch::Receiver<Arc<[SharedMcpStatus]>> {
        self.inner.chat_runtime.subscribe_shared_mcp_statuses()
    }

    pub fn set_mcp_shared_idle_shutdown(&self, policy: McpSharedIdleShutdown) {
        self.inner.chat_runtime.set_mcp_shared_idle_shutdown(policy);
    }

    pub fn start_shared_mcp_server(
        &self,
        server: McpServerConfig,
        cwd: Option<PathBuf>,
        cx: &App,
    ) -> impl Future<Output = Result<SharedMcpStatus>> + 'static + use<> {
        self.call_runtime(
            cx,
            "start shared MCP task failed",
            move |runtime| async move { runtime.start_shared_mcp_server(server, cwd).await },
        )
    }

    pub fn stop_shared_mcp_server(
        &self,
        server_id: McpServerId,
        cx: &App,
    ) -> impl Future<Output = ()> + 'static + use<> {
        let runtime = Arc::clone(&self.inner.chat_runtime);
        call_tokio_unit(cx, async move {
            runtime.stop_shared_mcp_server(&server_id).await;
        })
    }

    pub fn restart_shared_mcp_server(
        &self,
        server: McpServerConfig,
        cwd: Option<PathBuf>,
        cx: &App,
    ) -> impl Future<Output = Result<SharedMcpStatus>> + 'static + use<> {
        self.call_runtime(
            cx,
            "restart shared MCP task failed",
            move |runtime| async move { runtime.restart_shared_mcp_server(server, cwd).await },
        )
    }

    /// Lock-free snapshot of currently always-allowed MCP servers.
    pub fn always_allowed_mcp_servers(&self) -> Arc<[McpServerApproval]> {
        self.inner.chat_runtime.always_allowed_mcp_servers()
    }

    /// Lock-free subscription to always-allowed MCP server approval updates.
    pub fn subscribe_mcp_approvals(&self) -> watch::Receiver<Arc<[McpServerApproval]>> {
        self.inner.chat_runtime.subscribe_mcp_approvals()
    }

    pub fn revoke_mcp_server_approval(
        &self,
        server_name: &str,
        cx: &App,
    ) -> impl Future<Output = Result<bool>> + 'static + use<> {
        let server_name = server_name.to_string();
        self.call_runtime(
            cx,
            "revoke MCP approval task failed",
            move |runtime| async move { runtime.revoke_mcp_server_approval(&server_name).await },
        )
    }

    pub fn clear_all_mcp_server_approvals(
        &self,
        cx: &App,
    ) -> impl Future<Output = Result<bool>> + 'static + use<> {
        self.call_runtime(
            cx,
            "clear MCP approvals task failed",
            move |runtime| async move { runtime.clear_all_mcp_server_approvals().await },
        )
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
                let home_dir = resolve_home_dir();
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
        match server.transport {
            McpTransportConfig::Stdio { command, .. } => {
                spawn_bg(cx, move || probe_mcp_stdio(&command), on_result);
            }
            McpTransportConfig::Http { url, launch, .. }
            | McpTransportConfig::Sse { url, launch, .. } => {
                let tokio_task =
                    Tokio::spawn(
                        cx,
                        async move { probe_mcp_http(&url, launch.as_ref()).await },
                    );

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
        }
    }

    pub fn save_provider(
        &self,
        submitted: ProviderConfig,
        cx: &App,
    ) -> impl Future<Output = Result<ProviderConfig>> + 'static {
        self.call_runtime(cx, "Save provider task failed", move |runtime| async move {
            runtime.save_provider(&submitted).await
        })
    }

    pub fn save_providers_batch(
        &self,
        submitted: Vec<ProviderConfig>,
        cx: &App,
    ) -> impl Future<Output = Result<Vec<ProviderConfig>>> + 'static + use<> {
        self.call_runtime(
            cx,
            "Batch save providers task failed",
            move |runtime| async move { runtime.save_providers_batch(&submitted).await },
        )
    }

    pub fn delete_provider(&self, provider_id: &ProviderId, cx: &App) {
        self.inner
            .chat_runtime
            .delete_provider_detached(provider_id);
        self.invalidate_provider_pools_async(Some(provider_id.clone()), cx);
    }

    pub fn reset_builtin_provider(
        &self,
        provider_id: &ProviderId,
        existing_sort_order: Option<u32>,
        cx: &App,
    ) -> Result<ProviderConfig> {
        let template = self
            .inner
            .chat_runtime
            .reset_builtin_provider_detached(provider_id, existing_sort_order)?;
        self.invalidate_provider_pools_async(Some(provider_id.clone()), cx);
        Ok(template)
    }

    pub fn set_global_env(
        &self,
        submitted: Vec<ProviderEnvVar>,
        cx: &App,
    ) -> impl Future<Output = Result<Vec<ProviderEnvVar>>> + 'static {
        self.call_runtime(
            cx,
            "Save global env task failed",
            move |runtime| async move { runtime.set_global_env(&submitted).await },
        )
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

        spawn_tokio_or_else(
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

                run_detect_onboarding_harnesses(providers, secrets_by_provider, global_env).await
            },
            Vec::new,
            on_result,
        );
    }

    /// Probes all configured providers concurrently on Tokio for CLI availability and version.
    pub fn probe_all_providers(
        &self,
        cx: &mut App,
        on_result: impl FnOnce(Vec<ProviderStatusSnapshot>, &mut AsyncApp) + 'static,
    ) {
        let runtime = Arc::clone(&self.inner.chat_runtime);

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
        let runtime = Arc::clone(&self.inner.chat_runtime);
        spawn_tokio_opt(
            cx,
            async move { runtime.probe_provider(&provider_id).await.ok() },
            on_result,
        );
    }

    /// Discovers live models for a saved provider via the Tokio runtime and caches them in SQLite.
    pub fn refresh_provider_models(
        &self,
        provider_id: ProviderId,
        cx: &mut App,
        on_result: impl FnOnce(Result<ModelDiscoveryOutcome, String>, &mut AsyncApp) + 'static,
    ) {
        self.spawn_ready_runtime(
            cx,
            "Model discovery failed",
            "Runtime is still starting",
            move |runtime| async move { runtime.refresh_provider_models(&provider_id).await },
            on_result,
        );
    }

    /// Discovers live models using a materialized provider draft (without waiting for async save).
    pub fn refresh_provider_models_for_draft(
        &self,
        draft: ProviderConfig,
        cx: &mut App,
        on_result: impl FnOnce(Result<ModelDiscoveryOutcome, String>, &mut AsyncApp) + 'static,
    ) {
        self.spawn_ready_runtime(
            cx,
            "Model discovery failed",
            "Runtime is still starting",
            move |runtime| async move { runtime.refresh_provider_models_for_draft(&draft).await },
            on_result,
        );
    }

    /// Lock-free read of cached provider subscription quotas.
    pub fn get_provider_quotas(&self) -> Vec<ProviderQuotaSnapshot> {
        self.inner.chat_runtime.get_provider_quotas()
    }

    /// Subscribes to live and probed provider subscription quota updates.
    pub fn subscribe_provider_quotas(&self) -> watch::Receiver<Vec<ProviderQuotaSnapshot>> {
        self.inner.chat_runtime.subscribe_provider_quotas()
    }

    /// Probes subscription quotas for one or all supported providers via Tokio and relays results.
    pub fn refresh_provider_quota(
        &self,
        provider_id: Option<ProviderId>,
        force: bool,
        cx: &mut App,
        on_result: impl FnOnce(Result<Vec<ProviderQuotaSnapshot>, String>, &mut AsyncApp) + 'static,
    ) {
        let cached = self.get_provider_quotas();

        self.spawn_ready_runtime_or(
            cx,
            "Quota refresh failed",
            move || cached,
            move |runtime| async move { runtime.refresh_provider_quota(provider_id, force).await },
            on_result,
        );
    }

    /// Lock-free read of the current in-memory ccusage token usage snapshot.
    pub fn get_token_usage(&self) -> TokenUsageSnapshot {
        self.inner.chat_runtime.get_token_usage()
    }

    /// Subscribes to live ccusage token usage snapshot updates.
    pub fn subscribe_token_usage(&self) -> watch::Receiver<TokenUsageSnapshot> {
        self.inner.chat_runtime.subscribe_token_usage()
    }

    /// Probes local token usage via headless `npx ccusage@latest` on Tokio and relays the snapshot.
    pub fn refresh_token_usage(
        &self,
        options: RefreshTokenUsageOptions,
        cx: &mut App,
        on_result: impl FnOnce(Result<TokenUsageSnapshot, String>, &mut AsyncApp) + 'static,
    ) {
        let cached = self.get_token_usage();

        self.spawn_ready_runtime_or(
            cx,
            "Token usage refresh failed",
            move || cached,
            move |runtime| async move { runtime.refresh_token_usage(options).await },
            on_result,
        );
    }
}

fn verify_outcome(ok: bool, detail: impl Into<String>, started: Instant) -> McpVerifyOutcome {
    McpVerifyOutcome {
        ok,
        detail: detail.into(),
        latency_ms: started.elapsed().as_millis() as u64,
    }
}

fn probe_mcp_stdio(command: &str) -> McpVerifyOutcome {
    let started = Instant::now();
    let trimmed = command.trim();

    if trimmed.is_empty() {
        return verify_outcome(false, "Command is empty", started);
    }

    let env_map = LoginShellEnv::resolve();

    if let Some(resolved) = LoginShellEnv::resolve_executable(trimmed, &env_map) {
        verify_outcome(true, resolved.display().to_string(), started)
    } else {
        verify_outcome(false, format!("Executable not found: {trimmed}"), started)
    }
}

async fn probe_mcp_http(url: &str, launch: Option<&McpManagedLaunch>) -> McpVerifyOutcome {
    let started = Instant::now();

    let valid = match validate_mcp_http_url(url) {
        Ok(u) => u,
        Err(err) => return verify_outcome(false, err.user_message(), started),
    };

    if valid.contains("${PORT}") {
        return match launch {
            Some(cfg) => probe_mcp_stdio(&cfg.command),
            None => verify_outcome(
                false,
                "Dynamic ${PORT} URL requires enabling managed process launch",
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

    match timeout(Duration::from_secs(4), TcpStream::connect(&addr)).await {
        Ok(Ok(_stream)) => verify_outcome(true, format!("Connected to {addr}"), started),
        Ok(Err(err)) => launch.map_or_else(
            || verify_outcome(false, format!("Connection failed ({addr}): {err}"), started),
            |cfg| probe_mcp_stdio(&cfg.command),
        ),
        Err(_) => launch.map_or_else(
            || verify_outcome(false, format!("Connection timed out ({addr})"), started),
            |cfg| probe_mcp_stdio(&cfg.command),
        ),
    }
}
