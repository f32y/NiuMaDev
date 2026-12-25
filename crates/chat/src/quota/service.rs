//! Single-owner Tokio actor managing subscription quota probing, caching, backoff, and live merges.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::{Future, pending};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use nmd_agent_core::agent_client::{
    BoxFuture, ClaudeUsageProbeData, LiveRateLimitEvent, ProviderTelemetrySink,
};
use nmd_agent_core::error::ChatError;
use nmd_agent_core::host_events::{HostEvent, HostEventBus};
use nmd_agent_core::provider_env::provider_has_custom_endpoint;
use nmd_agent_core::time::now_ms;
use nmd_base::id::ProviderId;
use nmd_platform::login_env::LoginShellEnv;
use nmd_protocol::provider::ProviderType;
use nmd_protocol::quota::{
    ProviderQuotaSnapshot, ProviderQuotaSource, ProviderQuotaStatus,
    ProviderQuotaUnavailableReason, QuotaExtraUsage, is_quota_supported_kind, merge_quota_windows,
};
use nmd_storage::provider::{ProviderConfig, ProviderOptions};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until};

use super::antigravity::{ANTIGRAVITY_QUOTA_PROBE_TIMEOUT, probe_antigravity_quota};
use super::claude::{
    ClaudeScopedLimitNames, extract_claude_account_meta, normalize_claude_rate_limit_event,
    normalize_claude_usage_response, probe_claude_usage_standalone,
};
use super::codex::{
    extract_codex_account_meta, normalize_codex_rate_limit_update, normalize_codex_rate_limits,
};

pub const QUOTA_AUTO_REFRESH_TTL_MS: u64 = 5 * 60_000;
pub const QUOTA_LIVE_COALESCE_MS: u64 = 10_000;
pub const QUOTA_PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Returns whether a provider should be tracked and displayed under subscription quotas.
///
/// Providers with a custom API endpoint configured are treated as non-subscription endpoints
/// and excluded from subscription quota probing and display.
pub fn is_subscription_quota_provider(provider: &ProviderConfig) -> bool {
    is_quota_supported_kind(provider.ty()) && !provider_has_custom_endpoint(provider)
}

fn is_disabled_snapshot(snapshot: Option<&ProviderQuotaSnapshot>) -> bool {
    snapshot.is_some_and(|snap| {
        snap.status == ProviderQuotaStatus::Unavailable
            && snap.unavailable_reason == Some(ProviderQuotaUnavailableReason::Disabled)
    })
}

const ERROR_BACKOFF_STEPS_MS: &[u64] = &[30_000, 60_000, 120_000, 300_000, 600_000, 900_000];

/// Environment and cwd inputs resolved for a single provider probe.
pub struct ResolvedQuotaProbeEnv {
    pub env: BTreeMap<String, String>,
    pub env_overrides: BTreeMap<String, String>,
    pub unset_env: Vec<String>,
    pub cwd: PathBuf,
    pub debug_log_path: Option<PathBuf>,
}

/// Result produced by a provider-specific quota probe task.
pub struct QuotaProbeOutcome {
    pub snapshot: ProviderQuotaSnapshot,
    pub claude_scoped_names: Option<ClaudeScopedLimitNames>,
}

/// Raw response and account pair returned by a Codex rate-limits RPC probe.
pub type CodexRateLimitsPair = (Option<Value>, Option<Value>);

/// Host backend hooks invoked by the quota actor to list providers and execute probes.
pub trait QuotaProbeBackend: Send + Sync + 'static {
    fn list_providers(&self) -> BoxFuture<'_, Result<Vec<ProviderConfig>, ChatError>>;

    fn resolve_probe_env(
        &self,
        provider: ProviderConfig,
    ) -> BoxFuture<'_, Result<ResolvedQuotaProbeEnv, ChatError>>;

    fn read_active_claude_usage(
        &self,
        _provider_id: ProviderId,
        _timeout_duration: Duration,
    ) -> BoxFuture<'_, Result<Option<ClaudeUsageProbeData>, ChatError>> {
        Box::pin(async move { Ok(None) })
    }

    fn probe_codex_rate_limits(
        &self,
        _provider: ProviderConfig,
        _env: ResolvedQuotaProbeEnv,
        _timeout_duration: Duration,
    ) -> BoxFuture<'_, Result<CodexRateLimitsPair, ChatError>> {
        Box::pin(async move { Ok((None, None)) })
    }

    fn probe_provider(
        &self,
        provider: ProviderConfig,
        checked_at_ms: u64,
        timeout_duration: Duration,
    ) -> BoxFuture<'_, Result<QuotaProbeOutcome, ChatError>> {
        Box::pin(async move {
            let resolved = self.resolve_probe_env(provider.clone()).await?;

            match provider.ty() {
                ProviderType::Antigravity => {
                    let effective_timeout = timeout_duration.max(ANTIGRAVITY_QUOTA_PROBE_TIMEOUT);

                    let snapshot = probe_antigravity_quota(
                        &provider,
                        resolved.env,
                        resolved.unset_env,
                        resolved.cwd,
                        checked_at_ms,
                        effective_timeout,
                    )
                    .await?;

                    Ok(QuotaProbeOutcome {
                        snapshot,
                        claude_scoped_names: None,
                    })
                }
                ProviderType::Claude => {
                    if let Ok(Some(live)) = self
                        .read_active_claude_usage(provider.id.clone(), timeout_duration)
                        .await
                    {
                        let (snapshot, scoped) = normalize_claude_usage_response(
                            provider.id,
                            live.response.as_ref(),
                            live.account.as_ref(),
                            checked_at_ms,
                            ProviderQuotaSource::Sdk,
                        );

                        return Ok(QuotaProbeOutcome {
                            snapshot,
                            claude_scoped_names: Some(scoped),
                        });
                    }

                    let standalone = probe_claude_usage_standalone(
                        &provider,
                        resolved.env,
                        resolved.unset_env,
                        resolved.cwd,
                        timeout_duration,
                    )
                    .await?;

                    let Some(data) = standalone else {
                        return Ok(QuotaProbeOutcome {
                            snapshot: ProviderQuotaSnapshot::unavailable(
                                provider.id,
                                ProviderType::Claude,
                                None,
                                None,
                                None,
                                checked_at_ms,
                                ProviderQuotaUnavailableReason::NotInstalled,
                            ),
                            claude_scoped_names: None,
                        });
                    };

                    let (snapshot, scoped) = normalize_claude_usage_response(
                        provider.id,
                        data.response.as_ref(),
                        data.account.as_ref(),
                        checked_at_ms,
                        ProviderQuotaSource::Sdk,
                    );

                    Ok(QuotaProbeOutcome {
                        snapshot,
                        claude_scoped_names: Some(scoped),
                    })
                }
                ProviderType::Codex => {
                    let binary_path = match &provider.options {
                        ProviderOptions::Codex(opts) => {
                            if opts.binary_path.trim().is_empty() {
                                "codex"
                            } else {
                                opts.binary_path.trim()
                            }
                        }
                        _ => "codex",
                    };

                    if LoginShellEnv::resolve_executable(binary_path, &resolved.env).is_none() {
                        return Ok(QuotaProbeOutcome {
                            snapshot: ProviderQuotaSnapshot::unavailable(
                                provider.id,
                                ProviderType::Codex,
                                None,
                                None,
                                None,
                                checked_at_ms,
                                ProviderQuotaUnavailableReason::NotInstalled,
                            ),
                            claude_scoped_names: None,
                        });
                    }

                    let (response, account) = self
                        .probe_codex_rate_limits(provider.clone(), resolved, timeout_duration)
                        .await?;

                    let snapshot = normalize_codex_rate_limits(
                        provider.id,
                        response.as_ref(),
                        account.as_ref(),
                        checked_at_ms,
                        ProviderQuotaSource::Rpc,
                    );

                    Ok(QuotaProbeOutcome {
                        snapshot,
                        claude_scoped_names: None,
                    })
                }
                other => Ok(QuotaProbeOutcome {
                    snapshot: ProviderQuotaSnapshot::unavailable(
                        provider.id,
                        other,
                        None,
                        None,
                        None,
                        checked_at_ms,
                        ProviderQuotaUnavailableReason::Unsupported,
                    ),
                    claude_scoped_names: None,
                }),
            }
        })
    }
}

/// Timing policy for `ProviderQuotaService` (customizable in tests).
#[derive(Clone, Copy, Debug)]
pub struct QuotaServiceConfig {
    pub auto_refresh_ttl_ms: u64,
    pub live_coalesce_ms: u64,
    pub probe_timeout: Duration,
}

impl Default for QuotaServiceConfig {
    fn default() -> Self {
        Self {
            auto_refresh_ttl_ms: QUOTA_AUTO_REFRESH_TTL_MS,
            live_coalesce_ms: QUOTA_LIVE_COALESCE_MS,
            probe_timeout: QUOTA_PROBE_TIMEOUT,
        }
    }
}

enum QuotaActorMsg {
    Refresh {
        provider_id: Option<ProviderId>,
        force: bool,
        reply: Option<oneshot::Sender<Result<Vec<ProviderQuotaSnapshot>, ChatError>>>,
    },
    ProbeCompleted {
        provider_id: ProviderId,
        token: u64,
        result: Result<QuotaProbeOutcome, ChatError>,
        checked_at_ms: u64,
    },
    LiveRateLimit {
        provider_id: ProviderId,
        event: LiveRateLimitEvent,
    },
    SyncProviders(Vec<ProviderConfig>),
    InvalidateProvider(ProviderId),
    Shutdown,
}

/// Lock-free handle to the quota actor (`mpsc` commands + `watch` cached snapshot).
#[derive(Clone)]
pub struct ProviderQuotaService {
    cmd_tx: mpsc::UnboundedSender<QuotaActorMsg>,
    snapshots_rx: watch::Receiver<Vec<ProviderQuotaSnapshot>>,
}

/// Unstarted actor half returned by [`ProviderQuotaService::channel`].
pub struct QuotaActorRunner {
    cmd_tx: mpsc::UnboundedSender<QuotaActorMsg>,
    cmd_rx: mpsc::UnboundedReceiver<QuotaActorMsg>,
    snapshots_tx: watch::Sender<Vec<ProviderQuotaSnapshot>>,
}

impl ProviderQuotaService {
    /// Allocates the channel pair synchronously before a Tokio runtime is active.
    pub fn channel() -> (Self, QuotaActorRunner) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (snapshots_tx, snapshots_rx) = watch::channel(Vec::new());

        (
            Self {
                cmd_tx: cmd_tx.clone(),
                snapshots_rx,
            },
            QuotaActorRunner {
                cmd_tx,
                cmd_rx,
                snapshots_tx,
            },
        )
    }

    /// Spawns a standalone service directly on the current Tokio runtime (convenience for tests).
    pub fn spawn_with_backend(
        backend: Arc<dyn QuotaProbeBackend>,
        host_events: HostEventBus,
        config: QuotaServiceConfig,
    ) -> Self {
        let (service, runner) = Self::channel();
        tokio::spawn(runner.run(backend, host_events, config));
        service
    }

    /// Lock-free O(1) snapshot of the most recent cached quota list.
    pub fn get_quotas(&self) -> Vec<ProviderQuotaSnapshot> {
        self.snapshots_rx.borrow().clone()
    }

    /// Subscribes to quota snapshot updates via the underlying `watch` channel.
    pub fn subscribe(&self) -> watch::Receiver<Vec<ProviderQuotaSnapshot>> {
        self.snapshots_rx.clone()
    }

    /// Requests a quota refresh and awaits completion of all triggered probes.
    pub async fn refresh_quota(
        &self,
        provider_id: Option<ProviderId>,
        force: bool,
    ) -> Result<Vec<ProviderQuotaSnapshot>, ChatError> {
        let (tx, rx) = oneshot::channel();

        if self
            .cmd_tx
            .send(QuotaActorMsg::Refresh {
                provider_id,
                force,
                reply: Some(tx),
            })
            .is_err()
        {
            return Ok(self.get_quotas());
        }

        match rx.await {
            Ok(result) => result,
            Err(_) => Ok(self.get_quotas()),
        }
    }

    /// Fire-and-forget live rate-limit ingestion from an active Claude or Codex chat.
    pub fn ingest_live_rate_limit(&self, provider_id: ProviderId, event: LiveRateLimitEvent) {
        let _ = self
            .cmd_tx
            .send(QuotaActorMsg::LiveRateLimit { provider_id, event });
    }

    /// Reconciles cached snapshots against the latest provider catalog.
    pub fn sync_providers(&self, providers: Vec<ProviderConfig>) {
        let _ = self.cmd_tx.send(QuotaActorMsg::SyncProviders(providers));
    }

    /// Aborts any active probe and clears cached quota state for a modified/deleted provider.
    pub fn invalidate_provider(&self, provider_id: ProviderId) {
        let _ = self
            .cmd_tx
            .send(QuotaActorMsg::InvalidateProvider(provider_id));
    }

    /// Signals the actor task to abort active probes and terminate cleanly.
    pub fn shutdown(&self) {
        let _ = self.cmd_tx.send(QuotaActorMsg::Shutdown);
    }
}

impl ProviderTelemetrySink for ProviderQuotaService {
    fn record_live_rate_limit(&self, provider_id: ProviderId, event: LiveRateLimitEvent) {
        self.ingest_live_rate_limit(provider_id, event);
    }
}

struct ActiveProbe {
    token: u64,
    handle: JoinHandle<()>,
}

struct PendingRefreshRequest {
    pending_ids: HashSet<ProviderId>,
    reply: oneshot::Sender<Result<Vec<ProviderQuotaSnapshot>, ChatError>>,
}

#[derive(Default)]
struct ProviderQuotaState {
    snapshot: Option<ProviderQuotaSnapshot>,
    claude_scoped_names: Option<ClaudeScopedLimitNames>,
    failure_streak: usize,
    active_probe: Option<ActiveProbe>,
}

struct QuotaActor {
    cmd_tx: mpsc::UnboundedSender<QuotaActorMsg>,
    snapshots_tx: watch::Sender<Vec<ProviderQuotaSnapshot>>,
    backend: Arc<dyn QuotaProbeBackend>,
    host_events: HostEventBus,
    config: QuotaServiceConfig,
    providers: Vec<ProviderConfig>,
    provider_states: HashMap<ProviderId, ProviderQuotaState>,
    pending_refreshes: Vec<PendingRefreshRequest>,
    next_probe_token: u64,
    live_emit_deadline: Option<Instant>,
}

impl QuotaActorRunner {
    pub async fn run(
        self,
        backend: Arc<dyn QuotaProbeBackend>,
        host_events: HostEventBus,
        config: QuotaServiceConfig,
    ) {
        let initial_providers = backend.list_providers().await.unwrap_or_default();

        let mut actor = QuotaActor {
            cmd_tx: self.cmd_tx,
            snapshots_tx: self.snapshots_tx,
            backend,
            host_events,
            config,
            providers: initial_providers,
            provider_states: HashMap::new(),
            pending_refreshes: Vec::new(),
            next_probe_token: 1,
            live_emit_deadline: None,
        };
        actor.emit_now();
        actor.event_loop(self.cmd_rx).await;
    }
}

impl QuotaActor {
    async fn event_loop(mut self, mut cmd_rx: mpsc::UnboundedReceiver<QuotaActorMsg>) {
        loop {
            let sleep_fut: Pin<Box<dyn Future<Output = ()> + Send>> = match self.live_emit_deadline
            {
                Some(deadline) => Box::pin(sleep_until(deadline)),
                None => Box::pin(pending()),
            };

            tokio::select! {
                maybe_msg = cmd_rx.recv() => {
                    let Some(msg) = maybe_msg else {
                        break;
                    };
                    if !self.handle_message(msg).await {
                        break;
                    }
                }

                () = sleep_fut => {
                    self.live_emit_deadline = None;
                    self.emit_now();
                }
            }
        }

        for (_, state) in self.provider_states.drain() {
            if let Some(probe) = state.active_probe {
                probe.handle.abort();
            }
        }
    }

    async fn handle_message(&mut self, msg: QuotaActorMsg) -> bool {
        match msg {
            QuotaActorMsg::Refresh {
                provider_id,
                force,
                reply,
            } => {
                self.handle_refresh(provider_id, force, reply).await;
                true
            }
            QuotaActorMsg::ProbeCompleted {
                provider_id,
                token,
                result,
                checked_at_ms,
            } => {
                self.handle_probe_completed(provider_id, token, result, checked_at_ms);
                true
            }
            QuotaActorMsg::LiveRateLimit { provider_id, event } => {
                self.handle_live_rate_limit(provider_id, event);
                true
            }
            QuotaActorMsg::SyncProviders(providers) => {
                self.handle_sync_providers(providers);
                true
            }
            QuotaActorMsg::InvalidateProvider(provider_id) => {
                self.handle_invalidate_provider(&provider_id);
                true
            }
            QuotaActorMsg::Shutdown => false,
        }
    }

    fn make_idle_snapshot(provider: &ProviderConfig, now_ms_val: u64) -> ProviderQuotaSnapshot {
        if !provider.enabled {
            return ProviderQuotaSnapshot::unavailable(
                provider.id.clone(),
                provider.ty(),
                None,
                None,
                None,
                now_ms_val,
                ProviderQuotaUnavailableReason::Disabled,
            );
        }

        ProviderQuotaSnapshot::idle(provider.id.clone(), provider.ty())
    }

    fn build_ordered_quotas(&self) -> Vec<ProviderQuotaSnapshot> {
        let now_ms_val = now_ms();
        let mut out = Vec::new();

        for provider in &self.providers {
            if !is_subscription_quota_provider(provider) {
                continue;
            }

            if let Some(cached) = self
                .provider_states
                .get(&provider.id)
                .and_then(|s| s.snapshot.as_ref())
            {
                out.push(cached.clone());
            } else {
                out.push(Self::make_idle_snapshot(provider, now_ms_val));
            }
        }

        out
    }

    fn emit_now(&mut self) {
        self.live_emit_deadline = None;
        let next = self.build_ordered_quotas();

        if *self.snapshots_tx.borrow() == next {
            return;
        }

        self.snapshots_tx.send_replace(next.clone());
        self.host_events.emit(HostEvent::ProviderQuotas(next));
    }

    fn schedule_live_emit(&mut self) {
        if self.live_emit_deadline.is_some() {
            return;
        }
        if self.config.live_coalesce_ms == 0 {
            self.emit_now();
            return;
        }

        self.live_emit_deadline =
            Some(Instant::now() + Duration::from_millis(self.config.live_coalesce_ms));
    }

    async fn handle_refresh(
        &mut self,
        provider_id: Option<ProviderId>,
        force: bool,
        reply: Option<oneshot::Sender<Result<Vec<ProviderQuotaSnapshot>, ChatError>>>,
    ) {
        let mut state_changed = false;

        if let Ok(fresh_providers) = self.backend.list_providers().await {
            state_changed |= self.reconcile_providers(fresh_providers, false);
        }

        let targets: Vec<ProviderConfig> = if let Some(ref target_id) = provider_id {
            let Some(provider) = self.providers.iter().find(|p| &p.id == target_id).cloned() else {
                if state_changed {
                    self.emit_now();
                }

                if let Some(tx) = reply {
                    let _ = tx.send(Err(ChatError::not_found(format!(
                        "Provider \"{}\" was not found",
                        target_id.as_str()
                    ))));
                }

                return;
            };

            if !is_subscription_quota_provider(&provider) {
                if state_changed {
                    self.emit_now();
                }
                if let Some(tx) = reply {
                    let _ = tx.send(Ok(self.build_ordered_quotas()));
                }

                return;
            }

            vec![provider]
        } else {
            self.providers
                .iter()
                .filter(|p| is_subscription_quota_provider(p))
                .cloned()
                .collect()
        };

        let now_ms_val = now_ms();
        let mut waiting_ids = HashSet::new();

        for provider in targets {
            if self
                .provider_states
                .get(&provider.id)
                .is_some_and(|s| s.active_probe.is_some())
            {
                waiting_ids.insert(provider.id);
                continue;
            }

            if !provider.enabled {
                let state = self.provider_states.entry(provider.id.clone()).or_default();

                if !is_disabled_snapshot(state.snapshot.as_ref()) {
                    state.snapshot = Some(Self::make_idle_snapshot(&provider, now_ms_val));
                    state.failure_streak = 0;
                    state_changed = true;
                }

                continue;
            }

            if !force
                && let Some(cached) = self
                    .provider_states
                    .get(&provider.id)
                    .and_then(|s| s.snapshot.as_ref())
            {
                let within_ttl = now_ms_val.saturating_sub(cached.checked_at_ms)
                    < self.config.auto_refresh_ttl_ms;

                if cached.status == ProviderQuotaStatus::Ok && within_ttl {
                    continue;
                }
                if cached.status == ProviderQuotaStatus::Unavailable
                    && cached.unavailable_reason
                        != Some(ProviderQuotaUnavailableReason::ProbeFailed)
                    && within_ttl
                {
                    continue;
                }
                if cached
                    .retry_at_ms
                    .is_some_and(|retry_at| now_ms_val < retry_at)
                {
                    continue;
                }
            }

            let cached = self
                .provider_states
                .get(&provider.id)
                .and_then(|s| s.snapshot.clone());

            let fetching_snapshot = ProviderQuotaSnapshot {
                provider_id: provider.id.clone(),
                provider_type: provider.ty(),
                status: ProviderQuotaStatus::Fetching,
                source: cached.as_ref().and_then(|c| c.source),
                plan_type: cached.as_ref().and_then(|c| c.plan_type.clone()),
                email: cached.as_ref().and_then(|c| c.email.clone()),
                windows: cached
                    .as_ref()
                    .map(|c| c.windows.clone())
                    .unwrap_or_default(),
                extra_usage: cached.as_ref().and_then(|c| c.extra_usage.clone()),
                checked_at_ms: cached.as_ref().map(|c| c.checked_at_ms).unwrap_or(0),
                updated_at_ms: cached.as_ref().and_then(|c| c.updated_at_ms),
                unavailable_reason: None,
                error: None,
                retry_at_ms: None,
            };

            state_changed = true;
            let token = self.next_probe_token;
            self.next_probe_token = self.next_probe_token.wrapping_add(1);
            let provider_id = provider.id.clone();
            let provider_id_for_task = provider_id.clone();
            let backend = Arc::clone(&self.backend);
            let cmd_tx = self.cmd_tx.clone();
            let probe_timeout = self.config.probe_timeout;

            let handle = tokio::spawn(async move {
                let checked_at = now_ms();
                let result = backend
                    .probe_provider(provider, checked_at, probe_timeout)
                    .await;

                let _ = cmd_tx.send(QuotaActorMsg::ProbeCompleted {
                    provider_id: provider_id_for_task,
                    token,
                    result,
                    checked_at_ms: now_ms(),
                });
            });

            let state = self.provider_states.entry(provider_id.clone()).or_default();
            state.snapshot = Some(fetching_snapshot);
            state.active_probe = Some(ActiveProbe { token, handle });
            waiting_ids.insert(provider_id);
        }

        if state_changed {
            self.emit_now();
        }

        if let Some(tx) = reply {
            if waiting_ids.is_empty() {
                let _ = tx.send(Ok(self.build_ordered_quotas()));
            } else {
                self.pending_refreshes.push(PendingRefreshRequest {
                    pending_ids: waiting_ids,
                    reply: tx,
                });
            }
        }
    }

    fn handle_probe_completed(
        &mut self,
        provider_id: ProviderId,
        token: u64,
        result: Result<QuotaProbeOutcome, ChatError>,
        checked_at_ms: u64,
    ) {
        let is_current = self
            .provider_states
            .get(&provider_id)
            .and_then(|s| s.active_probe.as_ref())
            .is_some_and(|active| active.token == token);

        if !is_current {
            return;
        }
        if let Some(state) = self.provider_states.get_mut(&provider_id) {
            state.active_probe = None;
        }

        let provider = self
            .providers
            .iter()
            .find(|p| p.id == provider_id && is_subscription_quota_provider(p))
            .cloned();

        if let Some(provider) = provider {
            let state = self.provider_states.entry(provider_id.clone()).or_default();

            match result {
                Ok(outcome) => {
                    state.failure_streak = 0;
                    if let Some(scoped) = outcome.claude_scoped_names {
                        state.claude_scoped_names = Some(scoped);
                    }
                    state.snapshot = Some(outcome.snapshot);
                }
                Err(error) => {
                    let message = error.user_message();

                    tracing::debug!(
                        provider_id = provider_id.as_str(),
                        error = %message,
                        "quota probe failed"
                    );

                    let cached = state.snapshot.as_ref();
                    let retain = cached.is_some_and(ProviderQuotaSnapshot::has_display_data);
                    let next_streak = state.failure_streak + 1;
                    let backoff_idx = (next_streak - 1).min(ERROR_BACKOFF_STEPS_MS.len() - 1);
                    let retry_at_ms =
                        checked_at_ms.saturating_add(ERROR_BACKOFF_STEPS_MS[backoff_idx]);

                    let error_snapshot = ProviderQuotaSnapshot {
                        provider_id: provider_id.clone(),
                        provider_type: provider.ty(),
                        status: ProviderQuotaStatus::Error,
                        source: if retain {
                            cached.and_then(|c| c.source)
                        } else {
                            None
                        },
                        plan_type: if retain {
                            cached.and_then(|c| c.plan_type.clone())
                        } else {
                            None
                        },
                        email: if retain {
                            cached.and_then(|c| c.email.clone())
                        } else {
                            None
                        },
                        windows: if retain {
                            cached.map(|c| c.windows.clone()).unwrap_or_default()
                        } else {
                            Vec::new()
                        },
                        extra_usage: if retain {
                            cached.and_then(|c| c.extra_usage.clone())
                        } else {
                            None
                        },
                        checked_at_ms,
                        updated_at_ms: if retain {
                            cached.and_then(|c| c.updated_at_ms)
                        } else {
                            None
                        },
                        unavailable_reason: None,
                        error: Some(message),
                        retry_at_ms: Some(retry_at_ms),
                    };

                    state.failure_streak = next_streak;
                    state.snapshot = Some(error_snapshot);
                }
            }

            self.emit_now();
        }

        self.settle_pending_refreshes(&provider_id);
    }

    fn settle_pending_refreshes(&mut self, finished_id: &ProviderId) {
        let mut remaining = Vec::with_capacity(self.pending_refreshes.len());
        let mut ready_replies = Vec::new();

        for mut req in self.pending_refreshes.drain(..) {
            req.pending_ids.remove(finished_id);

            if req.pending_ids.is_empty() {
                ready_replies.push(req.reply);
            } else {
                remaining.push(req);
            }
        }

        self.pending_refreshes = remaining;

        if !ready_replies.is_empty() {
            let snapshot = self.build_ordered_quotas();
            for reply in ready_replies {
                let _ = reply.send(Ok(snapshot.clone()));
            }
        }
    }

    fn handle_live_rate_limit(&mut self, provider_id: ProviderId, event: LiveRateLimitEvent) {
        let Some(provider) = self.providers.iter().find(|p| p.id == provider_id) else {
            return;
        };
        if !provider.enabled || !is_subscription_quota_provider(provider) {
            return;
        }

        match event {
            LiveRateLimitEvent::Claude {
                rate_limit_info,
                account,
            } => {
                if provider.ty() != ProviderType::Claude {
                    return;
                }

                let scoped = self
                    .provider_states
                    .get(&provider_id)
                    .and_then(|s| s.claude_scoped_names.clone())
                    .unwrap_or_default();
                let updates = normalize_claude_rate_limit_event(&rate_limit_info, &scoped);

                if updates.is_empty() {
                    return;
                }

                let previous = self
                    .provider_states
                    .get(&provider_id)
                    .and_then(|s| s.snapshot.as_ref());
                let prev_windows = previous.map(|p| p.windows.as_slice()).unwrap_or(&[]);
                let (merged_windows, windows_changed) = merge_quota_windows(prev_windows, &updates);
                let (acct_plan, acct_email) = extract_claude_account_meta(account.as_ref());
                let next_plan = acct_plan.or_else(|| previous.and_then(|p| p.plan_type.clone()));
                let next_email = acct_email.or_else(|| previous.and_then(|p| p.email.clone()));

                if !windows_changed
                    && previous.is_some_and(|p| {
                        p.status == ProviderQuotaStatus::Ok
                            && p.plan_type == next_plan
                            && p.email == next_email
                    })
                {
                    return;
                }

                let now_ms_val = now_ms();
                let was_ok = previous.is_some_and(|p| p.status == ProviderQuotaStatus::Ok);
                let reached_exhaustion = updates.iter().any(|w| w.used_percent >= 100.0);
                let extra_usage = previous.and_then(|p| p.extra_usage.clone());
                let state = self.provider_states.entry(provider_id.clone()).or_default();
                state.failure_streak = 0;

                state.snapshot = Some(ProviderQuotaSnapshot {
                    provider_id,
                    provider_type: ProviderType::Claude,
                    status: ProviderQuotaStatus::Ok,
                    source: Some(ProviderQuotaSource::Live),
                    plan_type: next_plan,
                    email: next_email,
                    windows: merged_windows,
                    extra_usage,
                    checked_at_ms: now_ms_val,
                    updated_at_ms: Some(now_ms_val),
                    unavailable_reason: None,
                    error: None,
                    retry_at_ms: None,
                });

                if !was_ok || reached_exhaustion {
                    self.emit_now();
                } else {
                    self.schedule_live_emit();
                }
            }
            LiveRateLimitEvent::Codex {
                rate_limits,
                account,
            } => {
                if provider.ty() != ProviderType::Codex {
                    return;
                }

                let normalized = normalize_codex_rate_limit_update(&rate_limits);

                if normalized.ignored {
                    return;
                }

                let previous = self
                    .provider_states
                    .get(&provider_id)
                    .and_then(|s| s.snapshot.as_ref());
                let prev_windows = previous.map(|p| p.windows.as_slice()).unwrap_or(&[]);
                let (merged_windows, windows_changed) =
                    merge_quota_windows(prev_windows, &normalized.windows);

                let next_extra = match normalized.extra_usage {
                    Some(extra) => extra,
                    None => previous.and_then(|p| p.extra_usage.clone()),
                };

                let (acct_plan, acct_email) = extract_codex_account_meta(account.as_ref());
                let next_plan = normalized
                    .plan_type
                    .or(acct_plan)
                    .or_else(|| previous.and_then(|p| p.plan_type.clone()));
                let next_email = acct_email.or_else(|| previous.and_then(|p| p.email.clone()));

                let extra_changed = previous.map(|p| &p.extra_usage) != Some(&next_extra);
                let has_data = !merged_windows.is_empty()
                    || next_extra.as_ref().is_some_and(QuotaExtraUsage::is_enabled);

                if !has_data {
                    return;
                }
                if !windows_changed
                    && !extra_changed
                    && previous.is_some_and(|p| {
                        p.status == ProviderQuotaStatus::Ok
                            && p.plan_type == next_plan
                            && p.email == next_email
                    })
                {
                    return;
                }

                let now_ms_val = now_ms();
                let was_ok = previous.is_some_and(|p| p.status == ProviderQuotaStatus::Ok);
                let reached_exhaustion = normalized.windows.iter().any(|w| w.used_percent >= 100.0);
                let state = self.provider_states.entry(provider_id.clone()).or_default();
                state.failure_streak = 0;

                state.snapshot = Some(ProviderQuotaSnapshot {
                    provider_id,
                    provider_type: ProviderType::Codex,
                    status: ProviderQuotaStatus::Ok,
                    source: Some(ProviderQuotaSource::Live),
                    plan_type: next_plan,
                    email: next_email,
                    windows: merged_windows,
                    extra_usage: next_extra,
                    checked_at_ms: now_ms_val,
                    updated_at_ms: Some(now_ms_val),
                    unavailable_reason: None,
                    error: None,
                    retry_at_ms: None,
                });

                if !was_ok || reached_exhaustion {
                    self.emit_now();
                } else {
                    self.schedule_live_emit();
                }
            }
        }
    }

    fn handle_invalidate_provider(&mut self, provider_id: &ProviderId) {
        let Some(removed) = self.provider_states.remove(provider_id) else {
            return;
        };
        if let Some(active) = removed.active_probe {
            active.handle.abort();
        }

        self.emit_now();
        self.settle_pending_refreshes(provider_id);
    }

    fn handle_sync_providers(&mut self, providers: Vec<ProviderConfig>) {
        let _ = self.reconcile_providers(providers, true);
    }

    fn reconcile_providers(
        &mut self,
        providers: Vec<ProviderConfig>,
        emit_on_change: bool,
    ) -> bool {
        let mut list_changed = !self
            .providers
            .iter()
            .filter(|p| is_subscription_quota_provider(p))
            .map(|p| &p.id)
            .eq(providers
                .iter()
                .filter(|p| is_subscription_quota_provider(p))
                .map(|p| &p.id));

        self.providers = providers;
        let tracked_ids: Vec<ProviderId> = self.provider_states.keys().cloned().collect();
        let mut removed_ids = Vec::new();
        let now_ms_val = now_ms();

        for existing_id in tracked_ids {
            let current = self
                .providers
                .iter()
                .find(|p| p.id == existing_id && is_subscription_quota_provider(p));

            match current {
                None => {
                    if let Some(removed) = self.provider_states.remove(&existing_id)
                        && let Some(active) = removed.active_probe
                    {
                        active.handle.abort();
                    }

                    removed_ids.push(existing_id);
                    list_changed = true;
                }
                Some(current) if !current.enabled => {
                    if let Some(state) = self.provider_states.get_mut(&existing_id) {
                        if let Some(active) = state.active_probe.take() {
                            active.handle.abort();
                        }
                        if !is_disabled_snapshot(state.snapshot.as_ref()) {
                            state.snapshot = Some(Self::make_idle_snapshot(current, now_ms_val));
                            list_changed = true;
                        }
                    }

                    removed_ids.push(existing_id);
                }
                Some(_) => {
                    if let Some(state) = self.provider_states.get_mut(&existing_id)
                        && is_disabled_snapshot(state.snapshot.as_ref())
                    {
                        state.snapshot = None;
                        list_changed = true;
                    }
                }
            }
        }

        if emit_on_change {
            self.emit_now();
        }

        for id in removed_ids {
            self.settle_pending_refreshes(&id);
        }

        list_changed
    }
}
