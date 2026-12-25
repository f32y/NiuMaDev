//! Shared primitives for single-owner Tokio background probe actors (`ProviderQuotaService`
//! and `TokenUsageService`).

use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

/// Tracks a single active probe task alongside a monotonic token and optional probe metadata.
pub(crate) struct ActiveProbeSlot<M = ()> {
    pub(crate) token: u64,
    pub(crate) meta: M,
    handle: JoinHandle<()>,
}

impl<M> ActiveProbeSlot<M> {
    pub(crate) fn new(token: u64, meta: M, handle: JoinHandle<()>) -> Self {
        Self {
            token,
            meta,
            handle,
        }
    }

    pub(crate) fn abort(self) {
        self.handle.abort();
    }
}

/// Allocates the next non-zero probe token for an actor.
pub(crate) fn next_probe_token(counter: &mut u64) -> u64 {
    let token = *counter;
    *counter = counter.wrapping_add(1).max(1);
    token
}

/// Computes `(next_failure_streak, retry_at_ms)` using a clamped backoff step schedule.
pub(crate) fn next_error_backoff(
    steps_ms: &[u64],
    failure_streak: usize,
    now_ms: u64,
) -> (usize, u64) {
    let next_streak = failure_streak + 1;
    let backoff_idx = (next_streak - 1).min(steps_ms.len().saturating_sub(1));
    let retry_at_ms = now_ms.saturating_add(steps_ms.get(backoff_idx).copied().unwrap_or(0));
    (next_streak, retry_at_ms)
}

/// Returns whether a timestamp falls within `ttl_ms` of `now_ms`.
pub(crate) const fn within_ttl(now_ms: u64, checked_at_ms: u64, ttl_ms: u64) -> bool {
    now_ms.saturating_sub(checked_at_ms) < ttl_ms
}

/// Sends a command with a `oneshot` reply channel to an actor and falls back to the latest
/// `watch` snapshot if the actor has already shut down.
pub(crate) async fn request_watch_actor<Msg, Snap, E>(
    cmd_tx: &mpsc::UnboundedSender<Msg>,
    watch_rx: &watch::Receiver<Snap>,
    make_msg: impl FnOnce(oneshot::Sender<Result<Snap, E>>) -> Msg,
) -> Result<Snap, E>
where
    Snap: Clone,
{
    let (reply_tx, reply_rx) = oneshot::channel();

    if cmd_tx.send(make_msg(reply_tx)).is_err() {
        return Ok(watch_rx.borrow().clone());
    }

    match reply_rx.await {
        Ok(result) => result,
        Err(_) => Ok(watch_rx.borrow().clone()),
    }
}
