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
use tokio::task::JoinHandle;

use super::ccusage::{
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
                ctx.env,
                ctx.cwd,
                probe_now,
                range_days,
                ctx.timezone,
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

struct ActiveProbe {
    token: u64,
    scope: ProbeScope,
    handle: JoinHandle<()>,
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
    cmd_tx: mpsc::UnboundedSender<TokenUsageActorMsg>,
    watch_rx: watch::Receiver<TokenUsageSnapshot>,
}

/// Consumed once to spawn the single-owner Tokio actor backing [`TokenUsageService`].
pub struct TokenUsageActorRunner {
    cmd_tx: mpsc::UnboundedSender<TokenUsageActorMsg>,
    cmd_rx: mpsc::UnboundedReceiver<TokenUsageActorMsg>,
    watch_tx: watch::Sender<TokenUsageSnapshot>,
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

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (watch_tx, watch_rx) = watch::channel(initial);

        (
            Self {
                cmd_tx: cmd_tx.clone(),
                watch_rx,
            },
            TokenUsageActorRunner {
                cmd_tx,
                cmd_rx,
                watch_tx,
            },
        )
    }

    /// Lock-free read of the current in-memory token usage snapshot.
    pub fn get_snapshot(&self) -> TokenUsageSnapshot {
        self.watch_rx.borrow().clone()
    }

    /// Subscribes to live token usage snapshot transitions.
    pub fn subscribe(&self) -> watch::Receiver<TokenUsageSnapshot> {
        self.watch_rx.clone()
    }

    /// Refreshes token usage according to `options`, deduplicating or upgrading any in-flight probe.
    pub async fn refresh(
        &self,
        options: RefreshTokenUsageOptions,
    ) -> Result<TokenUsageSnapshot, ChatError> {
        let (reply_tx, reply_rx) = oneshot::channel();

        if self
            .cmd_tx
            .send(TokenUsageActorMsg::Refresh {
                options,
                reply: reply_tx,
            })
            .is_err()
        {
            return Ok(self.get_snapshot());
        }

        match reply_rx.await {
            Ok(result) => result,
            Err(_) => Ok(self.get_snapshot()),
        }
    }

    /// Aborts any active probe and shuts down the backing actor.
    pub fn shutdown(&self) {
        let _ = self.cmd_tx.send(TokenUsageActorMsg::Shutdown);
    }
}

impl TokenUsageActorRunner {
    /// Runs the single-owner actor loop until `Shutdown` or all handles are dropped.
    pub async fn run(
        self,
        backend: Arc<dyn TokenUsageProbeBackend>,
        config: TokenUsageServiceConfig,
    ) {
        let initial = self.watch_tx.borrow().clone();

        let mut actor = TokenUsageActor {
            cmd_tx: self.cmd_tx,
            cmd_rx: self.cmd_rx,
            watch_tx: self.watch_tx,
            backend,
            config,
            snapshot: initial,
            active_probe: None,
            pending_replies: Vec::new(),
            failure_streak: 0,
            next_token: 1,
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
    active_probe: Option<ActiveProbe>,
    pending_replies: Vec<oneshot::Sender<Result<TokenUsageSnapshot, ChatError>>>,
    failure_streak: usize,
    next_token: u64,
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
                    self.abort_active_probe();
                    self.resolve_pending_replies();
                    break;
                }
            }
        }

        self.abort_active_probe();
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

        if let Some(active) = self.active_probe.as_ref() {
            if !options.force && active.scope.covers(requested_scope) {
                self.pending_replies.push(reply);
                return;
            }

            // Caller needs a broader scope (e.g. sessions on opening Token Statistics) or forced refresh.
            self.abort_active_probe();
        }

        let current_ms = self.backend.now_ms();
        let timezone = self.backend.timezone();
        let anchor_date = local_date_from_ms(current_ms);
        let expected_since_date =
            format_iso_date(compute_since_date(requested_range_days, anchor_date));

        if !options.force {
            let same_day_window = self.snapshot.timezone == timezone
                && self.snapshot.range_days >= requested_range_days
                && self.snapshot.since_date <= expected_since_date
                && self.snapshot.checked_at_ms > 0
                && local_date_from_ms(self.snapshot.checked_at_ms) == anchor_date;

            if self.snapshot.status == TokenUsageStatus::Ok
                && same_day_window
                && (!options.include_sessions || self.snapshot.sessions_loaded)
                && current_ms.saturating_sub(self.snapshot.checked_at_ms)
                    < self.config.auto_refresh_ttl_ms
            {
                let _ = reply.send(Ok(self.snapshot.clone()));
                return;
            }
            if self.snapshot.status == TokenUsageStatus::Unavailable
                && self.snapshot.unavailable_reason
                    == Some(TokenUsageUnavailableReason::NpxNotFound)
                && current_ms.saturating_sub(self.snapshot.checked_at_ms)
                    < self.config.auto_refresh_ttl_ms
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

        let token = self.next_token;
        self.next_token = self.next_token.wrapping_add(1).max(1);

        let fetching = TokenUsageSnapshot {
            status: TokenUsageStatus::Fetching,
            unavailable_reason: None,
            error: None,
            retry_at_ms: None,
            ..self.snapshot.clone()
        };
        self.snapshot = fetching;
        self.emit_now();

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

        self.active_probe = Some(ActiveProbe {
            token,
            scope: requested_scope,
            handle,
        });
    }

    fn handle_probe_completed(
        &mut self,
        token: u64,
        scope: ProbeScope,
        result: Result<Box<TokenUsageSnapshot>, ChatError>,
        finished_at_ms: u64,
    ) {
        let is_current = self
            .active_probe
            .as_ref()
            .is_some_and(|active| active.token == token);

        if !is_current {
            return;
        }

        self.active_probe = None;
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

                self.failure_streak = 0;
                self.snapshot = probed;
            }
            Err(error) => {
                let message = error.user_message();
                tracing::debug!(error = %message, "ccusage token usage probe failed");
                let retain_previous = previous.has_display_data();
                let next_streak = self.failure_streak + 1;
                let backoff_idx = (next_streak - 1).min(ERROR_BACKOFF_STEPS_MS.len() - 1);
                let retry_at_ms =
                    finished_at_ms.saturating_add(ERROR_BACKOFF_STEPS_MS[backoff_idx]);

                let timezone = if retain_previous {
                    previous.timezone.clone()
                } else {
                    self.backend.timezone()
                };

                let range_days = if retain_previous {
                    previous.range_days
                } else {
                    scope.range_days
                };

                let since_date = if retain_previous {
                    previous.since_date.clone()
                } else {
                    format_iso_date(compute_since_date(
                        scope.range_days,
                        local_date_from_ms(finished_at_ms),
                    ))
                };

                self.failure_streak = next_streak;

                self.snapshot = TokenUsageSnapshot {
                    status: TokenUsageStatus::Error,
                    range_days,
                    timezone,
                    since_date,
                    daily: if retain_previous {
                        previous.daily.clone()
                    } else {
                        Vec::new()
                    },
                    totals: if retain_previous {
                        previous.totals
                    } else {
                        TokenUsageTotals::default()
                    },
                    sessions: if retain_previous {
                        previous.sessions.clone()
                    } else {
                        Vec::new()
                    },
                    sessions_loaded: retain_previous && previous.sessions_loaded,
                    checked_at_ms: finished_at_ms,
                    updated_at_ms: if retain_previous {
                        previous.updated_at_ms
                    } else {
                        None
                    },
                    unavailable_reason: None,
                    error: Some(message),
                    retry_at_ms: Some(retry_at_ms),
                };
            }
        }

        self.emit_now();
        self.resolve_pending_replies();
    }

    fn abort_active_probe(&mut self) {
        if let Some(active) = self.active_probe.take() {
            active.handle.abort();
        }
    }

    fn resolve_pending_replies(&mut self) {
        let snapshot = self.snapshot.clone();
        for reply in self.pending_replies.drain(..) {
            let _ = reply.send(Ok(snapshot.clone()));
        }
    }

    fn emit_now(&self) {
        let _ = self.watch_tx.send(self.snapshot.clone());
    }
}
