//! Shared GPUI helpers used across multiple `nmd_chat_ui` views.

use std::time::Duration;

use gpui::{Context, Task};

/// Keeps a 1-second periodic UI refresh ticker alive while `should_tick(this)` is true,
/// cancelling the task automatically as soon as the entity stops ticking or is dropped.
pub(crate) fn sync_elapsed_ticker<T: 'static>(
    this: &mut T,
    cx: &mut Context<T>,
    slot: fn(&mut T) -> &mut Option<Task<()>>,
    should_tick: fn(&T) -> bool,
) {
    if !should_tick(this) {
        *slot(this) = None;

        return;
    }

    if slot(this).is_some() {
        return;
    }

    *slot(this) = Some(cx.spawn(async move |this, cx| {
        loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;

            let keep_running = this
                .update(cx, |this, cx| {
                    if !should_tick(this) {
                        *slot(this) = None;

                        return false;
                    }

                    cx.notify();

                    true
                })
                .unwrap_or(false);

            if !keep_running {
                break;
            }
        }
    }));
}
