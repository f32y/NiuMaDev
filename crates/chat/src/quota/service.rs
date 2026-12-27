//! Single-owner Tokio actor managing subscription quota probing, caching, backoff, and live merges.

use std::collections::{HashMap, HashSet};
use std::future::{Future, pending};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use nmd_agent_core::agent_client::{
    BoxFuture, LiveRateLimitEvent, ProviderTelemetrySink, SharedAgentClient,
};
use nmd_agent_core::error::ChatError;
use nmd_agent_core::harness::{
    HarnessRegistry, NormalizedQuotaUpdate, QuotaProbeContext, QuotaProbeEnv, QuotaProbeOutcome,
};
use nmd_agent_core::host_events::{HostEvent, HostEventBus};
use nmd_agent_core::provider_env::{
    provider_has_custom_endpoint, provider_has_custom_endpoint_with_ops,
};
use nmd_agent_core::time::now_ms;
use nmd_base::FieldPatch;
use nmd_base::id::ProviderId;
use nmd_protocol::provider::ProviderType;
use nmd_protocol::quota::{
    ProviderQuotaSnapshot, ProviderQuotaSource, ProviderQuotaStatus,
    ProviderQuotaUnavailableReason, QuotaExtraUsage, QuotaWindow, is_quota_supported_kind,
    merge_quota_windows,
};
use nmd_storage::provider::ProviderConfig;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, sleep_until};

use crate::probe_actor::{
    BackoffTracker, ProbeSlot, ProbeTokenGen, WatchActorHandle, WatchActorRunner,
    publish_if_changed, resolve_ok_replies, watch_actor_channel, within_ttl,
};

pub const QUOTA_AUTO_REFRESH_TTL_MS: u64 = 5 * 60_000;
pub const QUOTA_LIVE_COALESCE_MS: u64 = 10_000;
pub const QUOTA_PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Returns whether a provider should be tracked and displayed under subscription quotas
/// using the active [`HarnessRegistry`].
pub fn is_subscription_quota_provider_in_registry(
    harnesses: &HarnessRegistry,
    provider: &ProviderConfig,
) -> bool {
    harnesses.get(provider.ty()).is_some_and(|harness| {
        harness.quota().is_some()
            && !provider_has_custom_endpoint_with_ops(provider, harness.config_ops())
    })
}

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

/// Host backend hooks invoked by the quota actor to list providers and execute probes.
pub trait QuotaProbeBackend: Send + Sync + 'static {
    fn harnesses(&self) -> &Arc<HarnessRegistry>;

    fn list_providers(&self) -> BoxFuture<'_, Result<Vec<ProviderConfig>, ChatError>>;

    fn resolve_probe_env(
        &self,
        provider: ProviderConfig,
    ) -> BoxFuture<'_, Result<QuotaProbeEnv, ChatError>>;

    fn active_client_for_provider(&self, _provider_id: &ProviderId) -> Option<SharedAgentClient> {
        None
    }

    fn probe_provider(
        &self,
        provider: ProviderConfig,
        checked_at_ms: u64,
        timeout_duration: Duration,
    ) -> BoxFuture<'_, Result<QuotaProbeOutcome, ChatError>> {
        Box::pin(async move {
            let Some(quota) = self
                .harnesses()
                .get(provider.ty())
                .and_then(|harness| harness.quota())
            else {
                let ty = provider.ty();

                return Ok(QuotaProbeOutcome {
                    snapshot: ProviderQuotaSnapshot::unavailable(
                        provider.id,
                        ty,
                        None,
                        None,
                        None,
                        checked_at_ms,
                        ProviderQuotaUnavailableReason::Unsupported,
                    ),
                });
            };

            let resolved = self.resolve_probe_env(provider.clone()).await?;
            let active_client = self.active_client_for_provider(&provider.id);
            let effective_timeout = timeout_duration.max(quota.min_probe_timeout());

            quota
                .probe(QuotaProbeContext {
                    provider: &provider,
                    env: &resolved,
                    active_client,
                    checked_at_ms,
                    timeout: effective_timeout,
                })
                .await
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
    LiveQuota {
        provider_id: ProviderId,
        update: NormalizedQuotaUpdate,
    },
    SyncProviders(Vec<ProviderConfig>),
    InvalidateProvider(ProviderId),
    Shutdown,
}

/// Lock-free handle to the quota actor (`mpsc` commands + `watch` cached snapshot).
#[derive(Clone)]
pub struct ProviderQuotaService {
    actor: WatchActorHandle<QuotaActorMsg, Vec<ProviderQuotaSnapshot>>,
}

/// Unstarted actor half returned by [`ProviderQuotaService::channel`].
pub struct QuotaActorRunner {
    runner: WatchActorRunner<QuotaActorMsg, Vec<ProviderQuotaSnapshot>>,
}

impl ProviderQuotaService {
    /// Allocates the channel pair synchronously before a Tokio runtime is active.
    pub fn channel() -> (Self, QuotaActorRunner) {
        let (actor, runner) = watch_actor_channel(Vec::new());
        (Self { actor }, QuotaActorRunner { runner })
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
        self.actor.snapshot()
    }

    /// Subscribes to quota snapshot updates via the underlying `watch` channel.
    pub fn subscribe(&self) -> watch::Receiver<Vec<ProviderQuotaSnapshot>> {
        self.actor.subscribe()
    }

    /// Requests a quota refresh and awaits completion of all triggered probes.
    pub async fn refresh_quota(
        &self,
        provider_id: Option<ProviderId>,
        force: bool,
    ) -> Result<Vec<ProviderQuotaSnapshot>, ChatError> {
        self.actor
            .request(|reply| QuotaActorMsg::Refresh {
                provider_id,
                force,
                reply: Some(reply),
            })
            .await
    }

    /// Fire-and-forget normalized live quota ingestion from any harness client.
    pub fn ingest_live_quota(&self, provider_id: ProviderId, update: NormalizedQuotaUpdate) {
        self.actor.send(QuotaActorMsg::LiveQuota {
            provider_id,
            update,
        });
    }

    /// Reconciles cached snapshots against the latest provider catalog.
    pub fn sync_providers(&self, providers: Vec<ProviderConfig>) {
        self.actor.send(QuotaActorMsg::SyncProviders(providers));
    }

    /// Aborts any active probe and clears cached quota state for a modified/deleted provider.
    pub fn invalidate_provider(&self, provider_id: ProviderId) {
        self.actor
            .send(QuotaActorMsg::InvalidateProvider(provider_id));
    }

    /// Signals the actor task to abort active probes and terminate cleanly.
    pub fn shutdown(&self) {
        self.actor.send(QuotaActorMsg::Shutdown);
    }
}

impl ProviderTelemetrySink for ProviderQuotaService {
    fn record_live_rate_limit(&self, _provider_id: ProviderId, _event: LiveRateLimitEvent) {}

    fn record_live_quota(&self, provider_id: ProviderId, update: NormalizedQuotaUpdate) {
        self.ingest_live_quota(provider_id, update);
    }
}

struct PendingRefreshRequest {
    pending_ids: HashSet<ProviderId>,
    reply: oneshot::Sender<Result<Vec<ProviderQuotaSnapshot>, ChatError>>,
}

#[derive(Default)]
struct ProviderQuotaState {
    snapshot: Option<ProviderQuotaSnapshot>,
    backoff: BackoffTracker,
    active_probe: ProbeSlot,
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
    tokens: ProbeTokenGen,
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
            cmd_tx: self.runner.cmd_tx,
            snapshots_tx: self.runner.watch_tx,
            backend,
            host_events,
            config,
            providers: initial_providers,
            provider_states: HashMap::new(),
            pending_refreshes: Vec::new(),
            tokens: ProbeTokenGen::default(),
            live_emit_deadline: None,
        };
        actor.emit_now();
        actor.event_loop(self.runner.cmd_rx).await;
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

        self.provider_states.clear();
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
            QuotaActorMsg::LiveQuota {
                provider_id,
                update,
            } => {
                self.handle_live_quota(provider_id, update);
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

    fn is_tracked_provider(&self, provider: &ProviderConfig) -> bool {
        is_subscription_quota_provider_in_registry(self.backend.harnesses(), provider)
    }

    fn build_ordered_quotas(&self) -> Vec<ProviderQuotaSnapshot> {
        let now_ms_val = now_ms();
        let mut out = Vec::new();

        for provider in &self.providers {
            if !self.is_tracked_provider(provider) {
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

        if publish_if_changed(&self.snapshots_tx, &next) {
            self.host_events.emit(HostEvent::ProviderQuotas(next));
        }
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

            if !self.is_tracked_provider(&provider) {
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
                .filter(|p| self.is_tracked_provider(p))
                .cloned()
                .collect()
        };

        let now_ms_val = now_ms();
        let mut waiting_ids = HashSet::new();

        for provider in targets {
            if self
                .provider_states
                .get(&provider.id)
                .is_some_and(|s| s.active_probe.is_active())
            {
                waiting_ids.insert(provider.id);
                continue;
            }

            if !provider.enabled {
                let state = self.provider_states.entry(provider.id.clone()).or_default();

                if !is_disabled_snapshot(state.snapshot.as_ref()) {
                    state.snapshot = Some(Self::make_idle_snapshot(&provider, now_ms_val));
                    state.backoff.reset();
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
                let fresh = within_ttl(
                    now_ms_val,
                    cached.checked_at_ms,
                    self.config.auto_refresh_ttl_ms,
                );

                if cached.status == ProviderQuotaStatus::Ok && fresh {
                    continue;
                }
                if cached.status == ProviderQuotaStatus::Unavailable
                    && cached.unavailable_reason
                        != Some(ProviderQuotaUnavailableReason::ProbeFailed)
                    && fresh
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
                checked_at_ms: cached.as_ref().map_or(0, |c| c.checked_at_ms),
                updated_at_ms: cached.as_ref().and_then(|c| c.updated_at_ms),
                unavailable_reason: None,
                error: None,
                retry_at_ms: None,
            };

            state_changed = true;
            let token = self.tokens.next();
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
            state.active_probe.start(token, (), handle);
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
        if !self
            .provider_states
            .get_mut(&provider_id)
            .is_some_and(|s| s.active_probe.complete(token))
        {
            return;
        }

        let provider = self
            .providers
            .iter()
            .find(|p| p.id == provider_id && self.is_tracked_provider(p))
            .cloned();

        if let Some(provider) = provider {
            let state = self.provider_states.entry(provider_id.clone()).or_default();

            match result {
                Ok(outcome) => {
                    state.backoff.reset();
                    state.snapshot = Some(outcome.snapshot);
                }
                Err(error) => {
                    let message = error.user_message();

                    tracing::debug!(
                        provider_id = provider_id.as_str(),
                        error = %message,
                        "quota probe failed"
                    );

                    let retained = state
                        .snapshot
                        .as_ref()
                        .filter(|snap| snap.has_display_data());
                    let retry_at_ms = state
                        .backoff
                        .record_failure(ERROR_BACKOFF_STEPS_MS, checked_at_ms);

                    state.snapshot = Some(ProviderQuotaSnapshot {
                        provider_id: provider_id.clone(),
                        provider_type: provider.ty(),
                        status: ProviderQuotaStatus::Error,
                        source: retained.and_then(|c| c.source),
                        plan_type: retained.and_then(|c| c.plan_type.clone()),
                        email: retained.and_then(|c| c.email.clone()),
                        windows: retained.map_or_else(Vec::new, |c| c.windows.clone()),
                        extra_usage: retained.and_then(|c| c.extra_usage.clone()),
                        checked_at_ms,
                        updated_at_ms: retained.and_then(|c| c.updated_at_ms),
                        unavailable_reason: None,
                        error: Some(message),
                        retry_at_ms: Some(retry_at_ms),
                    });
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
            resolve_ok_replies(ready_replies, &snapshot);
        }
    }

    fn handle_live_quota(&mut self, provider_id: ProviderId, update: NormalizedQuotaUpdate) {
        let Some(provider) = self.providers.iter().find(|p| p.id == provider_id) else {
            return;
        };
        if !provider.enabled
            || !self.is_tracked_provider(provider)
            || provider.ty() != update.harness_type
        {
            return;
        }

        let extra_override = match update.extra_usage {
            FieldPatch::Unchanged => None,
            FieldPatch::Clear => Some(None),
            FieldPatch::Set(extra) => Some(Some(extra)),
        };

        self.commit_live_update(
            provider_id,
            update.harness_type,
            &update.windows,
            extra_override,
            update.plan_type,
            update.email,
            update.require_display_data,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_live_update(
        &mut self,
        provider_id: ProviderId,
        provider_type: ProviderType,
        updates: &[QuotaWindow],
        extra_override: Option<Option<QuotaExtraUsage>>,
        incoming_plan: Option<String>,
        incoming_email: Option<String>,
        require_display_data: bool,
    ) {
        let previous = self
            .provider_states
            .get(&provider_id)
            .and_then(|s| s.snapshot.as_ref());
        let prev_windows = previous.map(|p| p.windows.as_slice()).unwrap_or(&[]);
        let (merged_windows, windows_changed) = merge_quota_windows(prev_windows, updates);

        let next_extra = match extra_override {
            Some(extra) => extra,
            None => previous.and_then(|p| p.extra_usage.clone()),
        };

        let next_plan = incoming_plan.or_else(|| previous.and_then(|p| p.plan_type.clone()));
        let next_email = incoming_email.or_else(|| previous.and_then(|p| p.email.clone()));
        let extra_changed = previous.map(|p| &p.extra_usage) != Some(&next_extra);

        if require_display_data
            && merged_windows.is_empty()
            && !next_extra.as_ref().is_some_and(QuotaExtraUsage::is_enabled)
        {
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
        let reached_exhaustion = updates.iter().any(|w| w.used_percent >= 100.0);
        let state = self.provider_states.entry(provider_id.clone()).or_default();
        state.backoff.reset();

        state.snapshot = Some(ProviderQuotaSnapshot {
            provider_id,
            provider_type,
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

    fn handle_invalidate_provider(&mut self, provider_id: &ProviderId) {
        self.backend
            .harnesses()
            .invalidate_quota_caches(Some(provider_id));

        if self.provider_states.remove(provider_id).is_none() {
            return;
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
        let harnesses = Arc::clone(self.backend.harnesses());

        let mut list_changed = !self
            .providers
            .iter()
            .filter(|p| is_subscription_quota_provider_in_registry(&harnesses, p))
            .map(|p| &p.id)
            .eq(providers
                .iter()
                .filter(|p| is_subscription_quota_provider_in_registry(&harnesses, p))
                .map(|p| &p.id));

        self.providers = providers;
        let tracked_ids: Vec<ProviderId> = self.provider_states.keys().cloned().collect();
        let mut removed_ids = Vec::new();
        let now_ms_val = now_ms();

        for existing_id in tracked_ids {
            let current = self.providers.iter().find(|p| {
                p.id == existing_id && is_subscription_quota_provider_in_registry(&harnesses, p)
            });

            match current {
                None => {
                    harnesses.invalidate_quota_caches(Some(&existing_id));
                    self.provider_states.remove(&existing_id);
                    removed_ids.push(existing_id);
                    list_changed = true;
                }
                Some(current) if !current.enabled => {
                    if let Some(state) = self.provider_states.get_mut(&existing_id) {
                        state.active_probe.abort();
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
