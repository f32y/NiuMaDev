use std::sync::Arc;
use std::time::Duration;

use gpui::{AppContext, Context, Focusable, ListOffset, ListState, Task, Window, px};
use nmd_terminal::{SearchCache, SearchMatch, SearchMatchLocation, build_search_match_index};

use crate::pane::TerminalPane;

const STREAM_FIND_DEBOUNCE: Duration = Duration::from_millis(180);

pub(super) struct FindWorkerState {
    cache: Option<SearchCache>,
    seq: u64,
    debounce_task: Option<Task<()>>,
    reschedule_needed: bool,
    reschedule_debounced: bool,
    clear_cache_pending: bool,
}

impl Default for FindWorkerState {
    fn default() -> Self {
        Self {
            cache: Some(SearchCache::default()),
            seq: 0,
            debounce_task: None,
            reschedule_needed: false,
            reschedule_debounced: false,
            clear_cache_pending: false,
        }
    }
}

impl FindWorkerState {
    fn cancel_pending(&mut self) {
        self.seq = self.seq.wrapping_add(1);
        self.debounce_task = None;
        self.reschedule_needed = false;
    }

    pub(super) fn reset_on_clear(&mut self) {
        if let Some(cache) = self.cache.as_mut() {
            cache.clear();
        } else {
            self.clear_cache_pending = true;
        }

        self.cancel_pending();
    }
}

impl TerminalPane {
    pub fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.controller.open_find();
        self.schedule_find_refresh(false, cx);
        let input_focus = self.find_input.read(cx).focus_handle(cx);
        window.focus(&input_focus, cx);
        self.find_input
            .update(cx, |input, cx| input.select_all_text(window, cx));
        cx.notify();
    }

    pub fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_find_state();
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    pub fn set_find_query(&mut self, query: impl Into<String>, cx: &mut Context<Self>) {
        let query = query.into();
        self.controller.open_find();
        self.controller.set_find_query(query.clone());
        self.find_input
            .update(cx, |input, cx| input.set_value(&query, cx));

        if self.controller.find.dirty {
            self.schedule_find_refresh(false, cx);
        }

        cx.notify();
    }

    pub(crate) fn toggle_find_case(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.controller.toggle_find_case();
        self.schedule_find_refresh(false, cx);
        cx.notify();
    }

    pub(crate) fn find_next(&mut self, cx: &mut Context<Self>) {
        self.step_find(true, cx);
    }

    pub(crate) fn find_prev(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.step_find(false, cx);
    }

    fn step_find(&mut self, forward: bool, cx: &mut Context<Self>) {
        if self.controller.find.dirty {
            self.schedule_find_refresh(false, cx);
        }

        let matched = if forward {
            self.controller.find_next()
        } else {
            self.controller.find_prev()
        };

        if let Some(matched) = matched {
            self.reveal_search_match(matched);
            cx.notify();
        }
    }

    pub(super) fn mark_find_dirty_if_active(&mut self) {
        if self.controller.find.open && !self.controller.find.query.is_empty() {
            self.controller.mark_find_dirty();
        }
    }

    pub(super) fn close_find_state(&mut self) {
        self.controller.close_find();
        self.find_worker.cancel_pending();
    }

    pub(super) fn schedule_find_refresh(&mut self, debounced: bool, cx: &mut Context<Self>) {
        if !self.controller.find.open {
            return;
        }

        if self.controller.find.query.is_empty() {
            self.find_worker.cancel_pending();
            self.controller.find.matches.clear();
            self.controller.find.match_index = Arc::default();
            self.controller.find.active_index = None;
            self.controller.find.dirty = false;
            return;
        }

        if debounced {
            if self.find_worker.debounce_task.is_some() {
                return;
            }

            if self.find_worker.cache.is_none() {
                self.find_worker.reschedule_needed = true;
                self.find_worker.reschedule_debounced = true;
                return;
            }

            self.find_worker.debounce_task = Some(cx.spawn(async move |weak, cx| {
                cx.background_executor().timer(STREAM_FIND_DEBOUNCE).await;

                let _ = weak.update(cx, |this, cx| {
                    this.find_worker.debounce_task = None;
                    if this.controller.find.open && this.controller.find.dirty {
                        this.launch_find_worker(cx);
                    }
                });
            }));

            return;
        }

        self.find_worker.debounce_task = None;
        self.launch_find_worker(cx);
    }

    fn launch_find_worker(&mut self, cx: &mut Context<Self>) {
        if !self.controller.find.open || self.controller.find.query.is_empty() {
            return;
        }
        let Some(mut cache) = self.find_worker.cache.take() else {
            self.find_worker.reschedule_needed = true;
            self.find_worker.reschedule_debounced = false;
            return;
        };

        self.find_worker.seq = self.find_worker.seq.wrapping_add(1);
        self.controller.find.dirty = false;
        let seq = self.find_worker.seq;
        let query = self.controller.find.query.clone();
        let options = self.controller.find.options;
        let blocks = self.session.block_snapshot();
        let reader = self.session.block_reader().clone();
        let frame = self.session.latest_frame();

        cx.spawn(async move |weak, cx| {
            let (mut cache, matches, match_index) = cx
                .background_spawn(async move {
                    let matches = cache.search(&query, options, &blocks, &reader, &frame);
                    let index = Arc::new(build_search_match_index(&matches));
                    (cache, matches, index)
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                if this.find_worker.clear_cache_pending {
                    cache.clear();
                    this.find_worker.clear_cache_pending = false;
                }

                this.find_worker.cache = Some(cache);

                if this.controller.find.open && this.find_worker.seq == seq {
                    this.controller.apply_find_results(matches, match_index);
                    this.notify_if_visible(cx);
                }

                if this.find_worker.reschedule_needed {
                    let debounced = this.find_worker.reschedule_debounced;
                    this.find_worker.reschedule_needed = false;
                    this.find_worker.reschedule_debounced = false;
                    if this.controller.find.open && !this.controller.find.query.is_empty() {
                        this.schedule_find_refresh(debounced, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn reveal_search_match(&mut self, matched: SearchMatch) {
        let cell_h = self.render_state.borrow().last_cell.height_px;

        let scroll_to_row = |list_state: &ListState, item_ix: usize, row: usize| {
            list_state.scroll_to(ListOffset {
                item_ix,
                offset_in_item: px(row as f32 * cell_h),
            });
        };

        match matched.location {
            SearchMatchLocation::FrozenBlock { block_id, row } => {
                let blocks = self.session.block_snapshot();

                if let Some(ix) = blocks
                    .entries()
                    .iter()
                    .position(|entry| entry.handle.id() == block_id)
                {
                    scroll_to_row(&self.list_state, ix, row);
                }
            }
            SearchMatchLocation::LiveViewport { row } => {
                let frame = self.session.latest_frame();
                let scrollback = frame.live_scrollback_rows();

                if scrollback > 0 && row < scrollback {
                    let live_ix = self.session.block_snapshot().entries().len();
                    scroll_to_row(&self.list_state, live_ix, row);
                } else {
                    self.list_state.scroll_to_end();
                }
            }
        }
    }
}
