//! Narrow GPUI domain stores owned by `AppState` for O(1) observer isolation.

pub use self::bots::{BotAutomationsStore, BotItemsStore};
pub use self::provider_health::ProviderHealthStore;
pub use self::quota::QuotaStore;
pub use self::token_usage::TokenUsageStore;

mod bots;
mod provider_health;
mod quota;
mod token_usage;

use std::time::Duration;

use gpui::{AsyncApp, Context, Task, WeakEntity};
use tokio::sync::watch;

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

pub(super) fn spawn_periodic_refresh<T: 'static>(
    initial_delay: Duration,
    interval: Duration,
    cx: &mut Context<T>,
    mut on_tick: impl FnMut(&WeakEntity<T>, bool, &mut AsyncApp) -> bool + 'static,
) -> Task<()> {
    cx.spawn(async move |this, cx| {
        cx.background_executor().timer(initial_delay).await;

        if !on_tick(&this, true, cx) {
            return;
        }

        loop {
            cx.background_executor().timer(interval).await;

            if !on_tick(&this, false, cx) {
                break;
            }
        }
    })
}
