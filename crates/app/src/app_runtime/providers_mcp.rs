//! Provider status probing, model discovery, onboarding, quota/usage refresh, and MCP probing.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use gpui::{App, AsyncApp};
use nmd_base::id::ProviderId;
use nmd_chat::mcp::{PORT_PLACEHOLDER, resolve_mcp_executable, uses_managed_port};
use nmd_chat::provider_ops::OnboardingHarnessCandidate;
use nmd_chat::runtime::CommitMode;
use nmd_chat::workspace::{
    DiscoveredExternalMcp, discover_external_mcp_configs, extract_http_host_port,
    validate_mcp_http_url,
};
use nmd_platform::path::resolve_home_dir;
use nmd_protocol::provider::{ProviderStatus, ProviderStatusSnapshot};
use nmd_storage::mcp::{McpKeyValueEntry, McpManagedLaunch, McpServerConfig, McpTransportConfig};
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::WorkspaceConfig;
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::app_runtime::{
    AppRuntime, McpVerifyOutcome, bridge_bg, bridge_tokio, bridge_tokio_err, now_ms,
};

impl AppRuntime {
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

        let runtime = Arc::clone(&self.inner.chat_runtime);

        bridge_tokio(
            cx,
            async move {
                runtime
                    .detect_onboarding_harnesses()
                    .await
                    .unwrap_or_default()
            },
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
