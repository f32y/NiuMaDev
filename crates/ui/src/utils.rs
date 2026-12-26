//! Shared UI utility helpers used across multiple `nmd_ui` components.

#[cfg(any(test, feature = "test-support"))]
use std::cell::Cell;
use std::cell::RefCell;
use std::time::{Duration, Instant};

use gpui::{App, EntityId, Task, Window};
use rustc_hash::FxHashMap;

use crate::status_indicator::AnimationClock;

struct ScheduledViewTick {
    generation: u64,
    deadline: Instant,
    _task: Task<()>,
}

#[derive(Default)]
struct ViewTickState {
    next_generation: u64,
    ticks: FxHashMap<EntityId, ScheduledViewTick>,
}

thread_local! {
    /// Per-view deduplicated frame-paced wake tasks on the UI thread.
    /// Ensures N concurrent animated elements (`ShimmerText`, `StreamFade`, etc.) inside the
    /// same view share ONE phase-aligned timer at the fastest requested cadence instead of
    /// staggering independent animations up to native VSync.
    static VIEW_FRAME_TICKS: RefCell<ViewTickState> = RefCell::new(ViewTickState::default());
}

struct ClearViewTickOnDrop {
    view_id: EntityId,
    generation: u64,
}

impl Drop for ClearViewTickOnDrop {
    fn drop(&mut self) {
        VIEW_FRAME_TICKS.with(|state| {
            if let Ok(mut state) = state.try_borrow_mut()
                && state
                    .ticks
                    .get(&self.view_id)
                    .is_some_and(|entry| entry.generation == self.generation)
            {
                state.ticks.remove(&self.view_id);
            }
        });
    }
}

/// Schedules a deduplicated, phase-aligned `cx.notify(view_id)` for `window.current_view()`
/// paced to `interval`. If the view already has an equal-or-sooner wake scheduled, this is a
/// no-op; if `interval` requires an earlier wake, the existing timer is replaced.
pub fn schedule_view_frame_tick(window: &mut Window, cx: &App, interval: Duration) {
    let view_id = window.current_view();
    let delay = AnimationClock::delay_until_next_tick(interval);
    let deadline = cx.background_executor().now() + delay;

    let generation = VIEW_FRAME_TICKS.with(|state| {
        let mut state = state.borrow_mut();

        if state
            .ticks
            .get(&view_id)
            .is_some_and(|entry| entry.deadline <= deadline)
        {
            return None;
        }

        state.next_generation = state.next_generation.wrapping_add(1);

        Some(state.next_generation)
    });

    let Some(generation) = generation else {
        return;
    };

    let task = window.spawn(cx, async move |cx| {
        let clear = ClearViewTickOnDrop {
            view_id,
            generation,
        };
        cx.background_executor().timer(delay).await;
        drop(clear);
        let _ = cx.update(move |_, cx| cx.notify(view_id));
    });

    let previous = VIEW_FRAME_TICKS.with(|state| {
        state.borrow_mut().ticks.insert(
            view_id,
            ScheduledViewTick {
                generation,
                deadline,
                _task: task,
            },
        )
    });
    drop(previous);
}

/// Render counter compiled as a zero-sized no-op outside tests and `test-support` builds.
#[derive(Debug, Default)]
pub struct RenderCounter {
    #[cfg(any(test, feature = "test-support"))]
    count: Cell<usize>,
}

impl RenderCounter {
    pub const fn new() -> Self {
        Self {
            #[cfg(any(test, feature = "test-support"))]
            count: Cell::new(0),
        }
    }

    #[inline]
    pub fn record(&self) {
        #[cfg(any(test, feature = "test-support"))]
        self.count.set(self.count.get().saturating_add(1));
    }

    #[inline]
    pub fn get(&self) -> usize {
        #[cfg(any(test, feature = "test-support"))]
        {
            self.count.get()
        }

        #[cfg(not(any(test, feature = "test-support")))]
        {
            0
        }
    }

    #[inline]
    pub fn reset(&self) {
        #[cfg(any(test, feature = "test-support"))]
        self.count.set(0);
    }
}
