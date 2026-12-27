//! Single-owner Tokio actor managing ccusage token usage probing, TTL caching,
//! in-flight scope upgrade deduplication, and exponential error backoff.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nmd_agent_core::agent_client::BoxFuture;
use nmd_agent_core::error::ChatError;
use nmd_agent_core::time::now_ms;
use nmd_platform::timezone::resolve_local_timezone;
use nmd_protocol::token_usage::{
    TOKEN_USAGE_DEFAULT_RANGE_DAYS, TokenUsageSnapshot, TokenUsageStatus, TokenUsageTotals,
    TokenUsageUnavailableReason, clamp_token_usage_range_days,
};
use tokio::sync::{mpsc, oneshot, watch};

use crate::probe_actor::{
    BackoffTracker, ProbeSlot, ProbeTokenGen, WatchActorHandle, WatchActorRunner,
    publish_if_changed, resolve_ok_replies, watch_actor_channel, within_ttl,
};
use crate::usage::ccusage::{
    CCUSAGE_PROBE_TIMEOUT, compute_since_date, format_iso_date, local_date_from_ms,
    probe_ccusage_token_usage,
};

pub const TOKEN_USAGE_AUTO_REFRESH_TTL_MS: u64 = 5 * 60_000;

const ERROR_BACKOFF_STEPS_MS: &[u64] = &[30_000, 60_000, 120_000, 300_000, 600_000];

/// Caller options for refreshing token usage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RefreshTokenUsageOptions {
    pub force: bool,
    pub range_days: Option<u32>,
    pub include_sessions: bool,
}

/// Environment, working directory, and timezone inputs resolved for a ccusage probe.
#[derive(Clone, Debug)]
pub struct ResolvedTokenUsageContext {
    pub env: BTreeMap<String, String>,
    pub extra_silent_env: Vec<(&'static str, &'static str)>,
    pub cwd: PathBuf,
    pub timezone: String,
}

/// Timing policy for `TokenUsageService` (customizable in tests).
#[derive(Clone, Copy, Debug)]
pub struct TokenUsageServiceConfig {
    pub auto_refresh_ttl_ms: u64,
    pub probe_timeout: Duration,
}

impl Default for TokenUsageServiceConfig {
    fn default() -> Self {
        Self {
            auto_refresh_ttl_ms: TOKEN_USAGE_AUTO_REFRESH_TTL_MS,
            probe_timeout: CCUSAGE_PROBE_TIMEOUT,
        }
    }
}

/// Host backend hooks invoked by the token usage actor to resolve environment and execute probes.
pub trait TokenUsageProbeBackend: Send + Sync + 'static {
    fn resolve_context(&self) -> BoxFuture<'_, Result<ResolvedTokenUsageContext, ChatError>>;

    fn now_ms(&self) -> u64 {
        now_ms()
    }

    fn timezone(&self) -> String {
        resolve_local_timezone()
    }

    fn probe_token_usage(
        &self,
        range_days: u32,
        include_sessions: bool,
        timeout_duration: Duration,
    ) -> BoxFuture<'_, Result<TokenUsageSnapshot, ChatError>> {
        Box::pin(async move {
            let ctx = self.resolve_context().await?;
            let probe_now = self.now_ms();

            probe_ccusage_token_usage(
                ctx,
                probe_now,
                range_days,
                include_sessions,
                timeout_duration,
            )
            .await
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProbeScope {
    range_days: u32,
    include_sessions: bool,
}

impl ProbeScope {
    const fn covers(self, requested: Self) -> bool {
        self.range_days >= requested.range_days
            && (self.include_sessions || !requested.include_sessions)
    }
}

enum TokenUsageActorMsg {
    Refresh {
        options: RefreshTokenUsageOptions,
        reply: oneshot::Sender<Result<TokenUsageSnapshot, ChatError>>,
    },
    ProbeCompleted {
        token: u64,
        scope: ProbeScope,
        result: Result<Box<TokenUsageSnapshot>, ChatError>,
        finished_at_ms: u64,
    },
    Shutdown,
}

/// Cloneable, lock-free handle to the single-owner token usage actor.
#[derive(Clone)]
pub struct TokenUsageService {
    actor: WatchActorHandle<TokenUsageActorMsg, TokenUsageSnapshot>,
}

/// Consumed once to spawn the single-owner Tokio actor backing [`TokenUsageService`].
pub struct TokenUsageActorRunner {
    runner: WatchActorRunner<TokenUsageActorMsg, TokenUsageSnapshot>,
}

impl TokenUsageService {
    /// Creates a connected handle and actor runner initialized with an idle snapshot.
    pub fn channel() -> (Self, TokenUsageActorRunner) {
        let now = now_ms();
        let anchor = local_date_from_ms(now);
        let since = format_iso_date(compute_since_date(TOKEN_USAGE_DEFAULT_RANGE_DAYS, anchor));

        let initial = TokenUsageSnapshot::idle(
            TOKEN_USAGE_DEFAULT_RANGE_DAYS,
            resolve_local_timezone(),
            since,
        );
        let (actor, runner) = watch_actor_channel(initial);

        (Self { actor }, TokenUsageActorRunner { runner })
    }

    /// Lock-free read of the current in-memory token usage snapshot.
    pub fn get_snapshot(&self) -> TokenUsageSnapshot {
        self.actor.snapshot()
    }

    /// Subscribes to live token usage snapshot transitions.
    pub fn subscribe(&self) -> watch::Receiver<TokenUsageSnapshot> {
        self.actor.subscribe()
    }

    /// Refreshes token usage according to `options`, deduplicating or upgrading any in-flight probe.
    pub async fn refresh(
        &self,
        options: RefreshTokenUsageOptions,
    ) -> Result<TokenUsageSnapshot, ChatError> {
        self.actor
            .request(|reply| TokenUsageActorMsg::Refresh { options, reply })
            .await
    }

    /// Aborts any active probe and shuts down the backing actor.
    pub fn shutdown(&self) {
        self.actor.send(TokenUsageActorMsg::Shutdown);
    }
}

impl TokenUsageActorRunner {
    /// Runs the single-owner actor loop until `Shutdown` or all handles are dropped.
    pub async fn run(
        self,
        backend: Arc<dyn TokenUsageProbeBackend>,
        config: TokenUsageServiceConfig,
    ) {
        let initial = self.runner.snapshot();

        let mut actor = TokenUsageActor {
            cmd_tx: self.runner.cmd_tx,
            cmd_rx: self.runner.cmd_rx,
            watch_tx: self.runner.watch_tx,
            backend,
            config,
            snapshot: initial,
            active_probe: ProbeSlot::default(),
            pending_replies: Vec::new(),
            backoff: BackoffTracker::default(),
            tokens: ProbeTokenGen::default(),
        };
        actor.run().await;
    }
}

struct TokenUsageActor {
    cmd_tx: mpsc::UnboundedSender<TokenUsageActorMsg>,
    cmd_rx: mpsc::UnboundedReceiver<TokenUsageActorMsg>,
    watch_tx: watch::Sender<TokenUsageSnapshot>,
    backend: Arc<dyn TokenUsageProbeBackend>,
    config: TokenUsageServiceConfig,
    snapshot: TokenUsageSnapshot,
    active_probe: ProbeSlot<ProbeScope>,
    pending_replies: Vec<oneshot::Sender<Result<TokenUsageSnapshot, ChatError>>>,
    backoff: BackoffTracker,
    tokens: ProbeTokenGen,
}

impl TokenUsageActor {
    async fn run(&mut self) {
        while let Some(msg) = self.cmd_rx.recv().await {
            match msg {
                TokenUsageActorMsg::Refresh { options, reply } => {
                    self.handle_refresh(options, reply);
                }
                TokenUsageActorMsg::ProbeCompleted {
                    token,
                    scope,
                    result,
                    finished_at_ms,
                } => {
                    self.handle_probe_completed(token, scope, result, finished_at_ms);
                }
                TokenUsageActorMsg::Shutdown => {
                    self.active_probe.abort();
                    resolve_ok_replies(self.pending_replies.drain(..), &self.snapshot);
                    break;
                }
            }
        }

        self.active_probe.abort();
    }

    fn handle_refresh(
        &mut self,
        options: RefreshTokenUsageOptions,
        reply: oneshot::Sender<Result<TokenUsageSnapshot, ChatError>>,
    ) {
        let requested_range_days = clamp_token_usage_range_days(Some(
            options
                .range_days
                .unwrap_or_else(|| TOKEN_USAGE_DEFAULT_RANGE_DAYS.max(self.snapshot.range_days)),
        ));

        let requested_scope = ProbeScope {
            range_days: requested_range_days,
            include_sessions: options.include_sessions,
        };

        if let Some(active_scope) = self.active_probe.meta() {
            if !options.force && active_scope.covers(requested_scope) {
                self.pending_replies.push(reply);
                return;
            }

            // Caller needs a broader scope (e.g. sessions on opening Token Statistics) or forced refresh.
            self.active_probe.abort();
        }

        let current_ms = self.backend.now_ms();
        let timezone = self.backend.timezone();
        let anchor_date = local_date_from_ms(current_ms);
        let expected_since_date =
            format_iso_date(compute_since_date(requested_range_days, anchor_date));

        if !options.force {
            let fresh = within_ttl(
                current_ms,
                self.snapshot.checked_at_ms,
                self.config.auto_refresh_ttl_ms,
            );

            let same_day_window = self.snapshot.timezone == timezone
                && self.snapshot.range_days >= requested_range_days
                && self.snapshot.since_date <= expected_since_date
                && self.snapshot.checked_at_ms > 0
                && local_date_from_ms(self.snapshot.checked_at_ms) == anchor_date;

            if self.snapshot.status == TokenUsageStatus::Ok
                && same_day_window
                && (!options.include_sessions || self.snapshot.sessions_loaded)
                && fresh
            {
                let _ = reply.send(Ok(self.snapshot.clone()));
                return;
            }
            if self.snapshot.status == TokenUsageStatus::Unavailable
                && self.snapshot.unavailable_reason
                    == Some(TokenUsageUnavailableReason::NpxNotFound)
                && fresh
            {
                let _ = reply.send(Ok(self.snapshot.clone()));
                return;
            }
            if !options.include_sessions
                && let Some(retry_at) = self.snapshot.retry_at_ms
                && current_ms < retry_at
            {
                let _ = reply.send(Ok(self.snapshot.clone()));
                return;
            }
        }

        let token = self.tokens.next();

        self.snapshot = TokenUsageSnapshot {
            status: TokenUsageStatus::Fetching,
            unavailable_reason: None,
            error: None,
            retry_at_ms: None,
            ..self.snapshot.clone()
        };

        publish_if_changed(&self.watch_tx, &self.snapshot);

        self.pending_replies.push(reply);
        let backend = Arc::clone(&self.backend);
        let cmd_tx = self.cmd_tx.clone();
        let probe_timeout = self.config.probe_timeout;

        let handle = tokio::spawn(async move {
            let result = backend
                .probe_token_usage(
                    requested_scope.range_days,
                    requested_scope.include_sessions,
                    probe_timeout,
                )
                .await
                .map(Box::new);

            let finished_at_ms = backend.now_ms();

            let _ = cmd_tx.send(TokenUsageActorMsg::ProbeCompleted {
                token,
                scope: requested_scope,
                result,
                finished_at_ms,
            });
        });

        self.active_probe.start(token, requested_scope, handle);
    }

    fn handle_probe_completed(
        &mut self,
        token: u64,
        scope: ProbeScope,
        result: Result<Box<TokenUsageSnapshot>, ChatError>,
        finished_at_ms: u64,
    ) {
        if !self.active_probe.complete(token) {
            return;
        }

        let previous = &self.snapshot;

        match result {
            Ok(probed) => {
                let mut probed = *probed;

                // Preserve already-loaded session details across lightweight daily-only refreshes.
                if probed.status == TokenUsageStatus::Ok
                    && !scope.include_sessions
                    && previous.sessions_loaded
                {
                    probed.sessions = previous.sessions.clone();
                    probed.sessions_loaded = true;
                }

                self.backoff.reset();
                self.snapshot = probed;
            }
            Err(error) => {
                let message = error.user_message();
                tracing::debug!(error = %message, "ccusage token usage probe failed");
                let retained = previous.has_display_data().then_some(previous);
                let retry_at_ms = self
                    .backoff
                    .record_failure(ERROR_BACKOFF_STEPS_MS, finished_at_ms);

                self.snapshot = TokenUsageSnapshot {
                    status: TokenUsageStatus::Error,
                    range_days: retained.map_or(scope.range_days, |p| p.range_days),
                    timezone: retained
                        .map_or_else(|| self.backend.timezone(), |p| p.timezone.clone()),
                    since_date: retained.map_or_else(
                        || {
                            format_iso_date(compute_since_date(
                                scope.range_days,
                                local_date_from_ms(finished_at_ms),
                            ))
                        },
                        |p| p.since_date.clone(),
                    ),
                    daily: retained.map_or_else(Vec::new, |p| p.daily.clone()),
                    totals: retained.map_or_else(TokenUsageTotals::default, |p| p.totals),
                    sessions: retained.map_or_else(Vec::new, |p| p.sessions.clone()),
                    sessions_loaded: retained.is_some_and(|p| p.sessions_loaded),
                    checked_at_ms: finished_at_ms,
                    updated_at_ms: retained.and_then(|p| p.updated_at_ms),
                    unavailable_reason: None,
                    error: Some(message),
                    retry_at_ms: Some(retry_at_ms),
                };
            }
        }

        publish_if_changed(&self.watch_tx, &self.snapshot);
        resolve_ok_replies(self.pending_replies.drain(..), &self.snapshot);
    }
}
