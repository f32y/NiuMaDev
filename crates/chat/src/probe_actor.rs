//! Shared primitives for single-owner Tokio background probe actors (`ProviderQuotaService`
//! and `TokenUsageService`).

use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

/// Cloneable, lock-free handle to a single-owner Tokio actor backed by `mpsc` commands and a
/// `watch` snapshot channel.
pub(crate) struct WatchActorHandle<Msg, Snap> {
    cmd_tx: mpsc::UnboundedSender<Msg>,
    watch_rx: watch::Receiver<Snap>,
}

impl<Msg, Snap> Clone for WatchActorHandle<Msg, Snap> {
    fn clone(&self) -> Self {
        Self {
            cmd_tx: self.cmd_tx.clone(),
            watch_rx: self.watch_rx.clone(),
        }
    }
}

impl<Msg, Snap> WatchActorHandle<Msg, Snap> {
    pub(crate) fn snapshot(&self) -> Snap
    where
        Snap: Clone,
    {
        self.watch_rx.borrow().clone()
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<Snap> {
        self.watch_rx.clone()
    }

    pub(crate) fn send(&self, msg: Msg) {
        let _ = self.cmd_tx.send(msg);
    }

    /// Sends a command with a `oneshot` reply channel and falls back to the latest `watch`
    /// snapshot if the actor has already shut down.
    pub(crate) async fn request<E>(
        &self,
        make_msg: impl FnOnce(oneshot::Sender<Result<Snap, E>>) -> Msg,
    ) -> Result<Snap, E>
    where
        Snap: Clone,
    {
        let (reply_tx, reply_rx) = oneshot::channel();

        if self.cmd_tx.send(make_msg(reply_tx)).is_err() {
            return Ok(self.snapshot());
        }

        match reply_rx.await {
            Ok(result) => result,
            Err(_) => Ok(self.snapshot()),
        }
    }
}

/// Unstarted actor half paired with [`WatchActorHandle`].
pub(crate) struct WatchActorRunner<Msg, Snap> {
    pub(crate) cmd_tx: mpsc::UnboundedSender<Msg>,
    pub(crate) cmd_rx: mpsc::UnboundedReceiver<Msg>,
    pub(crate) watch_tx: watch::Sender<Snap>,
}

impl<Msg, Snap> WatchActorRunner<Msg, Snap> {
    pub(crate) fn snapshot(&self) -> Snap
    where
        Snap: Clone,
    {
        self.watch_tx.borrow().clone()
    }
}

/// Allocates a connected `(WatchActorHandle, WatchActorRunner)` pair initialized with `initial`.
pub(crate) fn watch_actor_channel<Msg, Snap>(
    initial: Snap,
) -> (WatchActorHandle<Msg, Snap>, WatchActorRunner<Msg, Snap>) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (watch_tx, watch_rx) = watch::channel(initial);

    (
        WatchActorHandle {
            cmd_tx: cmd_tx.clone(),
            watch_rx,
        },
        WatchActorRunner {
            cmd_tx,
            cmd_rx,
            watch_tx,
        },
    )
}

/// Publishes `next` to `watch_tx` only when it differs from the current snapshot.
pub(crate) fn publish_if_changed<Snap: Clone + PartialEq>(
    watch_tx: &watch::Sender<Snap>,
    next: &Snap,
) -> bool {
    if *watch_tx.borrow() == *next {
        return false;
    }

    watch_tx.send_replace(next.clone());
    true
}

/// Resolves every pending `oneshot` reply channel with `Ok(snapshot.clone())`.
pub(crate) fn resolve_ok_replies<Snap: Clone, E>(
    replies: impl IntoIterator<Item = oneshot::Sender<Result<Snap, E>>>,
    snapshot: &Snap,
) {
    for reply in replies {
        let _ = reply.send(Ok(snapshot.clone()));
    }
}

/// Generates monotonic non-zero probe tokens for matching completion messages.
#[derive(Debug)]
pub(crate) struct ProbeTokenGen(u64);

impl Default for ProbeTokenGen {
    fn default() -> Self {
        Self(1)
    }
}

impl ProbeTokenGen {
    pub(crate) fn next(&mut self) -> u64 {
        let token = self.0;
        self.0 = self.0.wrapping_add(1).max(1);
        token
    }
}

struct ActiveProbeEntry<M> {
    token: u64,
    meta: M,
    handle: JoinHandle<()>,
}

/// Tracks at most one active probe task; dropping the slot aborts any unfinished probe.
pub(crate) struct ProbeSlot<M = ()> {
    active: Option<ActiveProbeEntry<M>>,
}

impl<M> Default for ProbeSlot<M> {
    fn default() -> Self {
        Self { active: None }
    }
}

impl<M> ProbeSlot<M> {
    pub(crate) const fn is_active(&self) -> bool {
        self.active.is_some()
    }

    pub(crate) fn meta(&self) -> Option<&M> {
        self.active.as_ref().map(|entry| &entry.meta)
    }

    pub(crate) fn start(&mut self, token: u64, meta: M, handle: JoinHandle<()>) {
        self.abort();
        self.active = Some(ActiveProbeEntry {
            token,
            meta,
            handle,
        });
    }

    pub(crate) fn complete(&mut self, token: u64) -> bool {
        if self
            .active
            .as_ref()
            .is_some_and(|entry| entry.token == token)
        {
            self.active = None;
            true
        } else {
            false
        }
    }

    pub(crate) fn abort(&mut self) {
        if let Some(entry) = self.active.take() {
            entry.handle.abort();
        }
    }
}

impl<M> Drop for ProbeSlot<M> {
    fn drop(&mut self) {
        self.abort();
    }
}

/// Tracks consecutive probe failures and computes clamped exponential retry timestamps.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct BackoffTracker {
    failure_streak: usize,
}

impl BackoffTracker {
    pub(crate) const fn reset(&mut self) {
        self.failure_streak = 0;
    }

    pub(crate) fn record_failure(&mut self, steps_ms: &[u64], now_ms: u64) -> u64 {
        self.failure_streak = self.failure_streak.saturating_add(1);
        let idx = (self.failure_streak - 1).min(steps_ms.len().saturating_sub(1));
        now_ms.saturating_add(steps_ms.get(idx).copied().unwrap_or(0))
    }
}

/// Returns whether a timestamp falls within `ttl_ms` of `now_ms`.
pub(crate) const fn within_ttl(now_ms: u64, checked_at_ms: u64, ttl_ms: u64) -> bool {
    now_ms.saturating_sub(checked_at_ms) < ttl_ms
}
