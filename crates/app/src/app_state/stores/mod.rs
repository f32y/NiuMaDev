//! Narrow GPUI domain stores owned by `AppState` for O(1) observer isolation.

pub use self::bots::{BotAutomationsStore, BotItemsStore};
pub use self::provider_health::ProviderHealthStore;
pub use self::quota::QuotaStore;
#[cfg(test)]
pub use self::remote_peers::RemoteSurfaceKind;
pub use self::remote_peers::{HostTarget, RemotePeersStore};
pub use self::token_usage::TokenUsageStore;

mod bots;
mod provider_health;
mod quota;
mod remote_peers;
mod token_usage;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use gpui::{AsyncApp, Context, Task, WeakEntity};
use nmd_base::id::ProviderId;
use nmd_protocol::bot::{BotAutomationsSnapshot, BotItemsSnapshot};
use nmd_protocol::quota::ProviderQuotaSnapshot;
use nmd_protocol::state::FrameRateLimit;
use nmd_protocol::token_usage::TokenUsageSnapshot;
use tokio::sync::watch;

use crate::app_runtime::{AppRuntime, DesktopRemotePeersSnapshot};

const PERIODIC_INITIAL_DELAY: Duration = Duration::from_secs(2);
const PERIODIC_REFRESH_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Narrow GPUI entity broadcasting window visibility, display refresh interval, and frame-rate
/// limit directly to leaf views without multi-hop forwarding chains.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowRuntimeState {
    window_visible: bool,
    display_refresh_interval: Option<Duration>,
    frame_rate_limit: FrameRateLimit,
}

impl WindowRuntimeState {
    pub const fn new(frame_rate_limit: FrameRateLimit) -> Self {
        Self {
            window_visible: true,
            display_refresh_interval: None,
            frame_rate_limit,
        }
    }

    pub const fn window_visible(&self) -> bool {
        self.window_visible
    }

    pub const fn display_refresh_interval(&self) -> Option<Duration> {
        self.display_refresh_interval
    }

    pub const fn frame_rate_limit(&self) -> FrameRateLimit {
        self.frame_rate_limit
    }

    fn set_field<T: PartialEq>(slot: &mut T, next: T, cx: &mut Context<Self>) -> bool {
        if *slot == next {
            return false;
        }

        *slot = next;
        cx.notify();

        true
    }

    pub fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) -> bool {
        Self::set_field(&mut self.window_visible, visible, cx)
    }

    pub fn set_display_refresh_interval(
        &mut self,
        interval: Option<Duration>,
        cx: &mut Context<Self>,
    ) -> bool {
        Self::set_field(&mut self.display_refresh_interval, interval, cx)
    }

    pub fn set_frame_rate_limit(&mut self, limit: FrameRateLimit, cx: &mut Context<Self>) -> bool {
        Self::set_field(&mut self.frame_rate_limit, limit, cx)
    }
}

/// Defers `cx.notify()` calls while the host window is hidden and flushes once visible again.
pub(super) struct VisibilityNotifier {
    window_visible: bool,
    dirty_while_hidden: bool,
}

impl Default for VisibilityNotifier {
    fn default() -> Self {
        Self::new()
    }
}

impl VisibilityNotifier {
    pub(super) const fn new() -> Self {
        Self {
            window_visible: true,
            dirty_while_hidden: false,
        }
    }

    pub(super) const fn is_visible(&self) -> bool {
        self.window_visible
    }

    pub(super) fn set_visible<T: 'static>(&mut self, visible: bool, cx: &mut Context<T>) {
        if self.window_visible == visible {
            return;
        }

        self.window_visible = visible;

        if visible && self.dirty_while_hidden {
            self.dirty_while_hidden = false;
            cx.notify();
        }
    }

    pub(super) fn notify<T: 'static>(&mut self, cx: &mut Context<T>) {
        if self.window_visible {
            self.dirty_while_hidden = false;
            cx.notify();
        } else {
            self.dirty_while_hidden = true;
        }
    }
}

/// Revision-tracked value slot with equality-checked updates so unchanged writes cause zero redraws.
#[derive(Default)]
pub(super) struct SnapshotSlot<T> {
    pub(super) value: T,
    pub(super) revision: u64,
}

impl<T> SnapshotSlot<T> {
    pub(super) const fn new(value: T) -> Self {
        Self { value, revision: 0 }
    }

    pub(super) fn bump(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    pub(super) fn replace_silent(&mut self, next: T) -> bool
    where
        T: PartialEq,
    {
        if self.value == next {
            return false;
        }

        self.value = next;

        true
    }

    pub(super) fn replace(&mut self, next: T) -> bool
    where
        T: PartialEq,
    {
        let changed = self.replace_silent(next);

        if changed {
            self.bump();
        }

        changed
    }

    pub(super) fn mutate(&mut self, update: impl FnOnce(&mut T) -> bool) -> bool {
        let changed = update(&mut self.value);

        if changed {
            self.bump();
        }

        changed
    }
}

/// Reusable core for GPUI snapshot stores backed by a `tokio::sync::watch` stream.
#[derive(Default)]
pub(super) struct WatchSnapshotStore<T> {
    pub(super) slot: SnapshotSlot<T>,
    pub(super) notifier: VisibilityNotifier,
    watch_task: Option<Task<()>>,
}

impl<T> WatchSnapshotStore<T> {
    pub(super) const fn new(initial: T) -> Self {
        Self {
            slot: SnapshotSlot::new(initial),
            notifier: VisibilityNotifier::new(),
            watch_task: None,
        }
    }

    pub(super) fn bump_and_notify<E: 'static>(&mut self, cx: &mut Context<E>) {
        self.slot.bump();
        self.notifier.notify(cx);
    }

    pub(super) fn apply<E: 'static>(&mut self, next: T, cx: &mut Context<E>) -> bool
    where
        T: PartialEq,
    {
        if !self.slot.replace(next) {
            return false;
        }

        self.notifier.notify(cx);

        true
    }

    pub(super) fn stop(&mut self) {
        self.watch_task = None;
    }

    pub(super) fn subscribe<E, V>(
        &mut self,
        rx: watch::Receiver<V>,
        cx: &mut Context<E>,
        apply: impl FnMut(&mut E, V, &mut Context<E>) + 'static,
    ) where
        E: 'static,
        V: Clone + Send + Sync + 'static,
    {
        self.watch_task = Some(spawn_watch_loop(rx, cx, apply));
    }

    pub(super) fn subscribe_then<E, V, R>(
        &mut self,
        rx: watch::Receiver<V>,
        cx: &mut Context<E>,
        apply: impl FnMut(&mut E, V, &mut Context<E>) -> R + 'static,
        after: impl FnMut(R, &mut AsyncApp) + 'static,
    ) where
        E: 'static,
        V: Clone + Send + Sync + 'static,
    {
        self.watch_task = Some(spawn_watch_loop_then(rx, cx, apply, after));
    }
}

macro_rules! impl_watch_store_accessors {
    ($($ty:ident => $getter:ident -> &$ret:ty;)*) => {
        $(
            impl $ty {
                pub fn revision(&self) -> u64 {
                    self.core.slot.revision
                }

                pub fn $getter(&self) -> &$ret {
                    &self.core.slot.value
                }

                pub fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
                    self.core.notifier.set_visible(visible, cx);
                }
            }
        )*
    };
}

impl_watch_store_accessors! {
    BotItemsStore => snapshot -> &Arc<BotItemsSnapshot>;
    BotAutomationsStore => snapshot -> &Arc<BotAutomationsSnapshot>;
    TokenUsageStore => snapshot -> &TokenUsageSnapshot;
    QuotaStore => quotas -> &BTreeMap<ProviderId, ProviderQuotaSnapshot>;
    RemotePeersStore => snapshot -> &DesktopRemotePeersSnapshot;
}

pub(super) fn spawn_watch_loop<T, V>(
    rx: watch::Receiver<V>,
    cx: &mut Context<T>,
    apply: impl FnMut(&mut T, V, &mut Context<T>) + 'static,
) -> Task<()>
where
    T: 'static,
    V: Clone + Send + Sync + 'static,
{
    spawn_watch_loop_then(rx, cx, apply, |(), _| {})
}

pub(super) fn spawn_watch_loop_then<T, V, R>(
    mut rx: watch::Receiver<V>,
    cx: &mut Context<T>,
    mut apply: impl FnMut(&mut T, V, &mut Context<T>) -> R + 'static,
    mut after: impl FnMut(R, &mut AsyncApp) + 'static,
) -> Task<()>
where
    T: 'static,
    V: Clone + Send + Sync + 'static,
{
    cx.spawn(async move |this, cx| {
        while rx.changed().await.is_ok() {
            let next = rx.borrow_and_update().clone();

            let Ok(output) = this.update(cx, |store, cx| apply(store, next, cx)) else {
                break;
            };

            after(output, cx);
        }
    })
}

pub(super) fn spawn_periodic_poll<T: 'static>(
    runtime: &AppRuntime,
    cx: &mut Context<T>,
    mut on_tick: impl FnMut(&WeakEntity<T>, bool, &mut AsyncApp) -> bool + 'static,
) -> Option<Task<()>> {
    runtime.data_dir()?;

    Some(cx.spawn(async move |this, cx| {
        cx.background_executor().timer(PERIODIC_INITIAL_DELAY).await;

        if !on_tick(&this, true, cx) {
            return;
        }

        loop {
            cx.background_executor()
                .timer(PERIODIC_REFRESH_INTERVAL)
                .await;

            if !on_tick(&this, false, cx) {
                break;
            }
        }
    }))
}
