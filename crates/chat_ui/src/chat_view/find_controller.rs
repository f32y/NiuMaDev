//! In-conversation FindBar state, match indexing, keyboard navigation, and viewport centering.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, AppContext, Bounds, Context, Entity, Focusable, IntoElement, KeyDownEvent,
    ListOffset, OperatingSystem, Pixels, SharedString, Subscription, Task, Window, px,
};
use nmd_i18n::{tr, translate_in_app};
use nmd_ui::{ActiveTheme, FindBar, TextInputEvent, TextInputView};
use rustc_hash::FxHashMap;

use crate::chat_find::{
    ChatFindMatch, FindIndexSnapshot, FindRowInputCache, RowFindHighlights, compute_find_index,
};
use crate::chat_view::{ChatView, ChatViewEvent, bounds_intersects_viewport};
use crate::disclosures::{DisclosureKind, DisclosureMountQuery, DisclosureStateExt};
use crate::selection::FindHighlightSpec;

const MAX_PREFILL_SELECTION_CHARS: usize = 120;
const FIND_BAR_TOP_CLEARANCE_PX: f32 = 56.0;
const FIND_BAR_BOTTOM_CLEARANCE_PX: f32 = 32.0;
const FIND_CENTER_MAX_ADJUSTMENTS: u8 = 4;
const FIND_CENTER_ANIMATION_SETTLE: Duration = Duration::from_millis(240);
const FIND_INPUT_DEBOUNCE: Duration = Duration::from_millis(60);
const STREAM_REINDEX_THROTTLE: Duration = Duration::from_millis(180);

#[derive(Clone, Copy, Debug)]
pub(super) struct FindCenterState {
    pub remaining_adjustments: u8,
    pub last_match_y: Option<Pixels>,
    pub settle_until: Option<Instant>,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum FindPostAction {
    PreserveAnchor,
    ActivateFirst,
    JumpToNewlyPrepended { prev_match_count: usize },
}

struct FindJob {
    target_gen: u64,
    query: String,
    query_lower: String,
    case_sensitive: bool,
    snapshot: FindIndexSnapshot,
}

#[derive(Default)]
pub(super) struct ChatFindState {
    pub open: bool,
    pub input: Option<Entity<TextInputView>>,
    pub input_sub: Option<Subscription>,
    pub query: String,
    pub query_lower: String,
    pub case_sensitive: bool,
    pub matches: Vec<ChatFindMatch>,
    pub row_highlights: FxHashMap<SharedString, Arc<RowFindHighlights>>,
    pub active_index: Option<usize>,
    pub indexed_generation: u64,
    pub in_flight_generation: Option<u64>,
    pub pending_delayed_action: Option<FindPostAction>,
    pub pending_delayed_query_emit: bool,
    pub search_seq: u64,
    pub search_task: Option<Task<()>>,
    pub row_input_cache: FindRowInputCache,
    pub last_stream_index_at: Option<Instant>,
    pub center_state: Option<FindCenterState>,
    pub earlier_match_count: usize,
    pub loading_earlier_match: bool,
    pub pending_jump_earlier_after_prepend: bool,
    pub active_rect: Rc<Cell<Option<Bounds<Pixels>>>>,
}

impl ChatFindState {
    pub(super) fn new() -> Self {
        Self {
            indexed_generation: u64::MAX,
            ..Self::default()
        }
    }

    fn cancel_search(&mut self) {
        self.search_seq = self.search_seq.wrapping_add(1);
        self.in_flight_generation = None;
        self.pending_delayed_action = None;
        self.pending_delayed_query_emit = false;
        self.search_task = None;
    }

    fn reset_earlier(&mut self) {
        self.earlier_match_count = 0;
        self.loading_earlier_match = false;
        self.pending_jump_earlier_after_prepend = false;
    }

    fn clear_matches(&mut self, content_gen: u64) {
        self.cancel_search();
        self.matches.clear();
        self.row_highlights.clear();
        self.active_index = None;
        self.indexed_generation = content_gen;
    }
}

impl ChatView {
    pub fn is_find_open(&self) -> bool {
        self.find.open
    }

    pub fn find_match_count(&self) -> usize {
        self.find.matches.len()
    }

    pub fn find_active_index(&self) -> Option<usize> {
        self.find.active_index
    }

    pub fn find_earlier_match_count(&self) -> usize {
        self.find.earlier_match_count
    }

    pub fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let was_open = self.find.open;
        let input = self.ensure_find_input(cx);
        self.find.open = true;

        if !was_open
            && let Some(next_query) = self.selected_text_prefix(MAX_PREFILL_SELECTION_CHARS)
        {
            input.update(cx, |view, cx| {
                view.set_text(next_query.clone(), window, cx);
            });
            self.find.query_lower = next_query.to_lowercase();
            self.find.query = next_query;
        }

        input.update(cx, |view, cx| {
            let handle = view.focus_handle(cx);
            window.focus(&handle, cx);
            view.select_all_text(window, cx);
        });

        self.rebuild_find_matches(true, cx);
        self.emit_find_query_changed(cx);
        cx.notify();
    }

    pub fn close_find(&mut self, cx: &mut Context<Self>) {
        if !self.find.open {
            return;
        }

        self.find.open = false;
        self.find.center_state = None;
        self.find.loading_earlier_match = false;
        self.find.pending_jump_earlier_after_prepend = false;
        self.find.cancel_search();
        self.find.active_rect.set(None);
        cx.emit(ChatViewEvent::FocusComposer);
        cx.notify();
    }

    pub fn set_find_query(&mut self, query: impl Into<String>, cx: &mut Context<Self>) {
        self.set_find_query_with_delay(query.into(), None, cx);
    }

    fn set_find_query_debounced(&mut self, query: String, cx: &mut Context<Self>) {
        self.set_find_query_with_delay(query, Some(FIND_INPUT_DEBOUNCE), cx);
    }

    fn set_find_query_with_delay(
        &mut self,
        next: String,
        delay: Option<Duration>,
        cx: &mut Context<Self>,
    ) {
        if self.find.query == next {
            return;
        }

        self.find.query_lower = next.to_lowercase();
        self.find.query = next;
        self.find.reset_earlier();
        self.find.indexed_generation = u64::MAX;

        if self.find.query.is_empty() || delay.is_none() {
            self.rebuild_find_matches(true, cx);
            self.emit_find_query_changed(cx);
        } else {
            self.find.last_stream_index_at = None;
            self.schedule_find_index(FindPostAction::ActivateFirst, delay, true, cx);
        }

        cx.notify();
    }

    pub fn toggle_find_case(&mut self, cx: &mut Context<Self>) {
        self.find.case_sensitive = !self.find.case_sensitive;
        self.find.reset_earlier();
        self.rebuild_find_matches(true, cx);
        self.emit_find_query_changed(cx);
        cx.notify();
    }

    pub fn find_next(&mut self, cx: &mut Context<Self>) {
        self.schedule_find_index_if_stale(true, cx);
        let count = self.find.matches.len();

        if count == 0 {
            return;
        }

        let next_idx = self.find.active_index.map_or(0, |cur| (cur + 1) % count);
        self.activate_find_match(next_idx, cx);
    }

    pub fn find_prev(&mut self, cx: &mut Context<Self>) {
        self.schedule_find_index_if_stale(true, cx);
        let count = self.find.matches.len();

        let at_start_with_earlier = (count == 0 || self.find.active_index == Some(0))
            && self.has_more_history()
            && self.find.earlier_match_count > 0
            && !self.find.loading_earlier_match
            && !self.find.query.is_empty();

        if at_start_with_earlier {
            self.find.loading_earlier_match = true;
            self.find.pending_jump_earlier_after_prepend = true;

            cx.emit(ChatViewEvent::LoadEarlierFindMatch {
                chat_id: self.chat_id.clone(),
                query: self.find.query.clone(),
                case_sensitive: self.find.case_sensitive,
                before_index: self.transcript.window.first_seq(),
            });

            cx.notify();

            return;
        }

        if count == 0 {
            return;
        }

        let prev_idx = match self.find.active_index {
            Some(0) | None => count - 1,
            Some(current) => current - 1,
        };

        self.activate_find_match(prev_idx, cx);
    }

    /// Updates the background count of matches residing in unloaded older transcript history.
    pub fn set_earlier_find_match_count(
        &mut self,
        query: &str,
        case_sensitive: bool,
        count: usize,
        cx: &mut Context<Self>,
    ) {
        if !self.find.open || self.find.query != query || self.find.case_sensitive != case_sensitive
        {
            return;
        }
        if self.find.earlier_match_count != count {
            self.find.earlier_match_count = count;
            cx.notify();
        }
    }

    /// Completes an asynchronous request to load an earlier history page containing a search hit.
    pub fn finish_earlier_find_load(&mut self, loaded: bool, cx: &mut Context<Self>) {
        self.find.loading_earlier_match = false;
        let should_jump = self.find.pending_jump_earlier_after_prepend;
        self.find.pending_jump_earlier_after_prepend = false;

        if loaded {
            let action = if should_jump {
                FindPostAction::JumpToNewlyPrepended {
                    prev_match_count: self.find.matches.len(),
                }
            } else {
                FindPostAction::PreserveAnchor
            };

            self.schedule_find_index(action, None, false, cx);
            self.emit_find_query_changed(cx);
        }

        cx.notify();
    }

    pub(super) fn sync_find_input_locale(&self, cx: &mut Context<Self>) {
        if let Some(input) = &self.find.input {
            let placeholder = translate_in_app(cx, "chat.find_placeholder");
            input.update(cx, |view, cx| view.set_placeholder(placeholder, cx));
        }
    }

    pub(super) fn clear_find_pending_center(&mut self) {
        self.find.center_state = None;
    }

    pub(super) fn schedule_find_index_if_stale(&mut self, force: bool, cx: &mut Context<Self>) {
        if !self.find.open {
            return;
        }

        if force && let Some(action) = self.find.pending_delayed_action.take() {
            let emit_query = self.find.pending_delayed_query_emit;
            self.find.pending_delayed_query_emit = false;

            if emit_query {
                self.emit_find_query_changed(cx);
            }

            self.schedule_find_index(action, None, false, cx);

            return;
        }

        let content_gen = self.row_cache.find_content_generation;

        if self.find.indexed_generation == content_gen {
            return;
        }

        if self.find.query.is_empty() {
            self.find.clear_matches(content_gen);
            return;
        }

        if !force
            && (self.find.in_flight_generation == Some(content_gen)
                || self.find.pending_delayed_action.is_some())
        {
            return;
        }

        let delay = if !force
            && self.is_turn_active()
            && let Some(last) = self.find.last_stream_index_at
        {
            let elapsed = cx
                .background_executor()
                .now()
                .saturating_duration_since(last);

            STREAM_REINDEX_THROTTLE
                .checked_sub(elapsed)
                .filter(|d| !d.is_zero())
        } else {
            None
        };

        self.schedule_find_index(FindPostAction::PreserveAnchor, delay, false, cx);
    }

    pub(super) fn find_highlight_for_row(
        &self,
        row_index: usize,
        row_key: &SharedString,
        cx: &App,
    ) -> Option<FindHighlightSpec> {
        if !self.find.open || self.find.query.is_empty() {
            return None;
        }

        let row_highlights = self.find.row_highlights.get(row_key).cloned()?;
        let theme = cx.theme();

        let active_match = self
            .find
            .active_index
            .and_then(|idx| self.find.matches.get(idx))
            .and_then(|m| {
                (m.row_index == row_index).then_some((m.segment_key, m.match_in_segment))
            });

        Some(FindHighlightSpec {
            row_highlights,
            active_match,
            match_bg: theme.warn.opacity(0.24),
            active_match_bg: theme.warn.opacity(0.56),
            active_rect_out: Rc::clone(&self.find.active_rect),
        })
    }

    pub(super) fn complete_find_center(
        &mut self,
        match_rect: Bounds<Pixels>,
        viewport_bounds: Bounds<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self.find.center_state.as_mut() else {
            return;
        };

        let top_limit = viewport_bounds.top() + px(FIND_BAR_TOP_CLEARANCE_PX);
        let bottom_limit = viewport_bounds.bottom() - px(FIND_BAR_BOTTOM_CLEARANCE_PX);
        let available_h = (bottom_limit - top_limit).max(px(1.0));

        let desired_delta = if match_rect.size.height >= available_h {
            // Tall non-text card (Mermaid/HTML/Math) exceeding the unobstructed band: align its
            // top edge just below FindBar clearance instead of oscillating around center.
            let delta = match_rect.top() - top_limit;
            (delta.abs() > px(2.0)).then_some(delta)
        } else if match_rect.top() < top_limit || match_rect.bottom() > bottom_limit {
            let desired_y = viewport_bounds.top() + viewport_bounds.size.height * 0.4;
            Some(match_rect.center().y - desired_y)
        } else {
            None
        };

        if desired_delta.is_none() {
            state.last_match_y = None;
        }

        self.viewport.scrolling_to_bottom = false;
        self.list_state.freeze_scroll_position();
        let stuck_at_boundary = state
            .last_match_y
            .is_some_and(|prev_y| (match_rect.center().y - prev_y).abs() < px(1.0));

        if let Some(delta) = desired_delta
            && delta.abs() >= px(1.0)
            && state.remaining_adjustments > 0
            && !stuck_at_boundary
        {
            let prev_offset = self.list_state.scroll_px_offset_for_scrollbar().y;
            self.list_state.scroll_by(delta);
            let next_offset = self.list_state.scroll_px_offset_for_scrollbar().y;
            state.remaining_adjustments -= 1;
            state.last_match_y = Some(match_rect.center().y);

            if (next_offset - prev_offset).abs() >= px(0.5) {
                cx.notify();
                return;
            }
        } else {
            // Cancel any in-flight `scroll_to_smooth` so it does not keep coasting out of view.
            let current = self.list_state.logical_scroll_top();
            self.list_state.scroll_to(current);
        }

        let still_settling = state
            .settle_until
            .is_some_and(|deadline| cx.background_executor().now() < deadline);

        if !still_settling {
            self.find.center_state = None;
        }
    }

    pub(super) fn handle_find_shortcut_key(
        &mut self,
        event: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.find.open {
            return false;
        }

        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;

        let is_find_again = if cx.platform_info().os == OperatingSystem::Mac {
            (mods.platform && !mods.control && !mods.alt && key.eq_ignore_ascii_case("g"))
                || key == "f3"
        } else {
            key == "f3" || (mods.control && !mods.alt && key.eq_ignore_ascii_case("g"))
        };

        if is_find_again {
            if mods.shift {
                self.find_prev(cx);
            } else {
                self.find_next(cx);
            }

            return true;
        }
        if key == "escape" {
            self.close_find(cx);
            return true;
        }

        false
    }

    pub(super) fn render_find_bar_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.find.open {
            return None;
        }

        let input = self.find.input.as_ref()?.clone();
        let loaded_count = self.find.matches.len();
        let earlier_count = self.find.earlier_match_count;

        let counter_text = if self.find.query.is_empty() {
            SharedString::new_static("")
        } else if loaded_count == 0 && earlier_count == 0 {
            tr!(cx, "chat.find_no_results")
        } else if loaded_count == 0 {
            SharedString::from(format!("0 / +{earlier_count}"))
        } else {
            let current = self.find.active_index.map_or(1, |idx| idx + 1);

            if earlier_count > 0 {
                SharedString::from(format!("{current} / {loaded_count}+{earlier_count}"))
            } else {
                SharedString::from(format!("{current} / {loaded_count}"))
            }
        };

        let selector_chat_id = self.chat_id.clone();

        let bar = FindBar::new("chat-find-bar", input)
            .debug_selector(move || format!("chat-find-bar:{}", selector_chat_id.as_str()))
            .counter_text(counter_text)
            .case_sensitive(self.find.case_sensitive)
            .match_case_tooltip(tr!(cx, "chat.find_match_case"))
            .on_capture_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                if event.keystroke.key.as_str() == "enter" && event.keystroke.modifiers.shift {
                    cx.stop_propagation();
                    this.find_prev(cx);
                    return;
                }

                if this.handle_find_shortcut_key(event, cx) {
                    cx.stop_propagation();
                }
            }))
            .on_toggle_case(cx.listener(|this, _, _window, cx| this.toggle_find_case(cx)))
            .on_prev(cx.listener(|this, _, _window, cx| this.find_prev(cx)))
            .on_next(cx.listener(|this, _, _window, cx| this.find_next(cx)))
            .on_close(cx.listener(|this, _, _window, cx| this.close_find(cx)));

        Some(bar.into_any_element())
    }

    fn ensure_find_input(&mut self, cx: &mut Context<Self>) -> Entity<TextInputView> {
        if let Some(existing) = &self.find.input {
            return existing.clone();
        }

        let placeholder = translate_in_app(cx, "chat.find_placeholder");

        let input = cx.new(|cx| {
            TextInputView::new(cx)
                .placeholder(placeholder)
                .rounded_rect()
                .height(px(26.0))
        });

        let sub = cx.subscribe(
            &input,
            |this, _input, event: &TextInputEvent, cx| match event {
                TextInputEvent::Changed(value) => {
                    this.set_find_query_debounced(value.to_string(), cx);
                }
                TextInputEvent::Submit(_) => this.find_next(cx),
                TextInputEvent::Escape => this.close_find(cx),
            },
        );

        self.find.input = Some(input.clone());
        self.find.input_sub = Some(sub);

        input
    }

    fn rebuild_find_matches(&mut self, scroll_to_first: bool, cx: &mut Context<Self>) {
        if self.find.query.is_empty() {
            self.find
                .clear_matches(self.row_cache.find_content_generation);
            self.find.center_state = None;
            self.find.last_stream_index_at = None;
            return;
        }

        let action = if scroll_to_first {
            FindPostAction::ActivateFirst
        } else {
            FindPostAction::PreserveAnchor
        };

        self.find.last_stream_index_at = None;
        self.schedule_find_index(action, None, false, cx);
    }

    fn capture_find_job(&mut self) -> FindJob {
        let target_gen = self.row_cache.find_content_generation;
        let snapshot = self
            .find
            .row_input_cache
            .snapshot(self.transcript.grouper.rows());
        self.find.in_flight_generation = Some(target_gen);

        FindJob {
            target_gen,
            query: self.find.query.clone(),
            query_lower: self.find.query_lower.clone(),
            case_sensitive: self.find.case_sensitive,
            snapshot,
        }
    }

    fn schedule_find_index(
        &mut self,
        post_action: FindPostAction,
        delay: Option<Duration>,
        emit_query_on_fire: bool,
        cx: &mut Context<Self>,
    ) {
        self.find.search_seq = self.find.search_seq.wrapping_add(1);
        let seq = self.find.search_seq;

        let immediate = if delay.is_none() {
            self.find.pending_delayed_action = None;
            self.find.pending_delayed_query_emit = false;
            Some(self.capture_find_job())
        } else {
            self.find.in_flight_generation = None;
            self.find.pending_delayed_action = Some(post_action);
            self.find.pending_delayed_query_emit |= emit_query_on_fire;
            None
        };

        self.find.search_task = Some(cx.spawn(async move |this, cx| {
            let job = if let Some(prepared) = immediate {
                prepared
            } else {
                if let Some(wait) = delay {
                    cx.background_executor().timer(wait).await;
                }

                let captured = this
                    .update(cx, |this, cx| {
                        if !this.find.open
                            || this.find.search_seq != seq
                            || this.find.query.is_empty()
                        {
                            return None;
                        }

                        this.find.pending_delayed_action = None;
                        let should_emit = this.find.pending_delayed_query_emit;
                        this.find.pending_delayed_query_emit = false;

                        if should_emit {
                            this.emit_find_query_changed(cx);
                        }

                        Some(this.capture_find_job())
                    })
                    .ok()
                    .flatten();

                let Some(prepared) = captured else {
                    return;
                };

                prepared
            };

            let target_gen = job.target_gen;

            let result = cx
                .background_spawn(async move {
                    compute_find_index(
                        job.snapshot,
                        &job.query,
                        &job.query_lower,
                        job.case_sensitive,
                    )
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                if !this.find.open || this.find.search_seq != seq {
                    return;
                }

                this.find.search_task = None;
                this.find.in_flight_generation = None;
                this.find.indexed_generation = target_gen;
                this.find.last_stream_index_at = this
                    .is_turn_active()
                    .then(|| cx.background_executor().now());

                let prev_anchor = this
                    .find
                    .active_index
                    .and_then(|idx| this.find.matches.get(idx))
                    .map(|m| (m.row_key.clone(), m.segment_key, m.match_in_segment));

                this.find.matches = result.matches;
                this.find.row_highlights = result.row_highlights;

                if this.find.matches.is_empty() {
                    this.find.active_index = None;
                    this.find.center_state = None;
                    cx.notify();
                    return;
                }

                match post_action {
                    FindPostAction::ActivateFirst => this.activate_find_match(0, cx),
                    FindPostAction::JumpToNewlyPrepended { prev_match_count } => {
                        let added = this.find.matches.len().saturating_sub(prev_match_count);
                        this.activate_find_match(added.saturating_sub(1), cx);
                    }
                    FindPostAction::PreserveAnchor => {
                        this.find.active_index = prev_anchor
                            .and_then(|(key, segment_key, match_in_segment)| {
                                this.find.matches.iter().position(|m| {
                                    m.row_key == key
                                        && m.segment_key == segment_key
                                        && m.match_in_segment == match_in_segment
                                })
                            })
                            .or(Some(0));

                        cx.notify();
                    }
                }
            });
        }));
    }

    fn activate_find_match(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(target) = self.find.matches.get(index).cloned() else {
            return;
        };

        self.find.active_index = Some(index);
        let mut animated_expansion = false;

        if let Some(code_key) = &target.expand_code_block
            && self
                .disclosures
                .markdown_view_toggles
                .insert(code_key.clone())
        {
            self.pause_tail_if_active();
            if code_key.as_ref().ends_with("-user-expand") {
                animated_expansion = true;
            }
            self.row_cache.bump_rows_generation();
            self.remeasure_row_by_key(&target.row_key);
        }

        if target.expand_work_group.is_some() || target.expand_semantic_group.is_some() {
            let is_exiting = |kind: DisclosureKind, key: &Option<SharedString>| {
                key.as_ref().is_some_and(|k| {
                    self.disclosures.animated.is_kind_mounted(kind, k.as_ref())
                        && !self.disclosures.animated.is_kind_open(kind, k.as_ref())
                })
            };
            let was_exiting = is_exiting(DisclosureKind::WorkGroup, &target.expand_work_group)
                || is_exiting(DisclosureKind::SemanticGroup, &target.expand_semantic_group);

            if self.open_work_group_for_find(
                &target.row_key,
                target.expand_work_group.as_ref(),
                target.expand_semantic_group.as_ref(),
            ) && was_exiting
            {
                animated_expansion = true;
            }
        }

        self.viewport.pinned_jump_turn = None;
        self.viewport.scrolling_to_bottom = false;
        let settle_until = animated_expansion
            .then(|| cx.background_executor().now() + FIND_CENTER_ANIMATION_SETTLE);

        self.find.center_state = Some(FindCenterState {
            remaining_adjustments: FIND_CENTER_MAX_ADJUSTMENTS,
            last_match_y: None,
            settle_until,
        });

        self.find.active_rect.set(None);

        let viewport = self.list_state.viewport_bounds();

        let row_in_viewport = viewport.size.height > px(0.0)
            && self
                .list_state
                .bounds_for_item(target.row_index)
                .is_some_and(|b| bounds_intersects_viewport(b, viewport));

        if row_in_viewport {
            self.list_state.freeze_scroll_position();
            let current = self.list_state.logical_scroll_top();
            self.list_state.scroll_to(current);
        } else {
            // Jump directly by logical item index so `ListAlignment::Bottom` + `FollowMode::Tail`
            // does not snap back to the tail and unmeasured height estimates do not cause drift.
            self.list_state.scroll_to(ListOffset {
                item_ix: target.row_index,
                offset_in_item: px(0.0),
            });
        }

        cx.notify();
    }

    fn emit_find_query_changed(&mut self, cx: &mut Context<Self>) {
        if !self.find.open {
            return;
        }
        if !self.has_more_history() {
            self.find.earlier_match_count = 0;
            return;
        }

        cx.emit(ChatViewEvent::FindQueryChanged {
            chat_id: self.chat_id.clone(),
            query: self.find.query.clone(),
            case_sensitive: self.find.case_sensitive,
            before_index: self.transcript.window.first_seq(),
        });
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::Duration;

    use gpui::{
        AppContext as _, Bounds, Entity, Focusable as _, ListOffset, Pixels, SharedString,
        TestAppContext, VisualTestContext, WindowAppearance, px,
    };
    use nmd_base::id::{ChatId, ToolCallId, TranscriptItemId};
    use nmd_i18n::{ResolvedLocale, UiLocale};
    use nmd_protocol::chat::{
        AssistantMessageItem, ChatPatch, ChatPhase, ChatSnapshot, ThoughtItem, ToolCallItem,
        ToolCallStatus, ToolCallType, TranscriptItem, UserMessageItem, ViewCursor, ViewOp,
        ViewSlots,
    };
    use nmd_protocol::state::ChatWidthPreference;

    use super::{
        ChatView, ChatViewEvent, FIND_BAR_BOTTOM_CLEARANCE_PX, FIND_BAR_TOP_CLEARANCE_PX,
        FIND_INPUT_DEBOUNCE, STREAM_REINDEX_THROTTLE,
    };
    use crate::disclosures::{DisclosureKind, DisclosureStateExt};

    fn init_env(cx: &mut TestAppContext) {
        cx.update(|cx| {
            nmd_ui::init(cx, WindowAppearance::Light);
            UiLocale::set(cx, ResolvedLocale::En);
        });
    }

    fn user_item(id: &str, turn: u32, text: &str, created_at_ms: u64) -> TranscriptItem {
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from(id),
            turn,
            text: text.to_string(),
            attachments: Vec::new(),
            references: None,
            async_question_replies: None,
            created_at_ms,
        }))
    }

    fn assistant_item(
        id: &str,
        turn: u32,
        text: impl Into<String>,
        streaming: bool,
        created_at_ms: u64,
    ) -> TranscriptItem {
        TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from(id),
            turn,
            text: text.into(),
            images: None,
            async_questions: None,
            streaming,
            created_at_ms,
        }))
    }

    fn thought_item(id: &str, turn: u32, text: &str, created_at_ms: u64) -> TranscriptItem {
        TranscriptItem::Thought(Box::new(ThoughtItem {
            id: TranscriptItemId::from(id),
            turn,
            text: text.to_string(),
            streaming: false,
            created_at_ms,
        }))
    }

    fn snapshot_of(chat_id: &ChatId, phase: ChatPhase, items: Vec<TranscriptItem>) -> ChatSnapshot {
        let len = items.len();

        ChatSnapshot {
            chat_id: chat_id.clone(),
            cursor: ViewCursor {
                revision: 1,
                start_index: 0,
                end_index: len,
                total_items: len,
            },
            items,
            slots: ViewSlots {
                phase,
                ..Default::default()
            },
        }
    }

    fn append_patch(chat_id: &ChatId, from: u64, to: u64, item_id: &str, delta: &str) -> ChatPatch {
        ChatPatch {
            chat_id: chat_id.clone(),
            from_revision: from,
            to_revision: to,
            ops: vec![ViewOp::AppendText {
                item_id: TranscriptItemId::from(item_id),
                delta: delta.to_string(),
            }],
        }
    }

    fn mount_window_view<'a>(
        cx: &'a mut TestAppContext,
        chat_id: &ChatId,
    ) -> (Entity<ChatView>, &'a mut VisualTestContext) {
        let cid = chat_id.clone();
        cx.add_window_view(move |_window, cx| {
            ChatView::new(cid.clone(), "Test", ChatWidthPreference::Comfortable, cx)
        })
    }

    fn pump_frames(visual_cx: &mut VisualTestContext, count: usize, step_ms: u64) {
        visual_cx.run_until_parked();

        for _ in 0..count {
            if step_ms > 0 {
                visual_cx
                    .background_executor
                    .advance_clock(Duration::from_millis(step_ms));
            }

            visual_cx.update(|window, cx| window.simulate_next_frame(cx));
            visual_cx.run_until_parked();
        }
    }

    fn open_and_search(
        view: &Entity<ChatView>,
        visual_cx: &mut VisualTestContext,
        query: &str,
        frames: usize,
        step_ms: u64,
    ) {
        let q = query.to_string();
        view.update_in(visual_cx, |view, window, cx| {
            view.open_find(window, cx);
            view.set_find_query(q, cx);
        });
        pump_frames(visual_cx, frames, step_ms);
    }

    fn activate_and_pump(
        view: &Entity<ChatView>,
        visual_cx: &mut VisualTestContext,
        idx: usize,
        frames: usize,
    ) {
        view.update(visual_cx, |view, cx| view.activate_find_match(idx, cx));
        pump_frames(visual_cx, frames, 20);
    }

    fn assert_idle_renders(view: &Entity<ChatView>, visual_cx: &mut VisualTestContext) {
        let settled = view.read_with(visual_cx, |v, _| v.render_count());
        visual_cx.run_until_parked();
        assert_eq!(view.read_with(visual_cx, |v, _| v.render_count()), settled);
    }

    fn assert_within_clearance(rect: Bounds<Pixels>, viewport: Bounds<Pixels>, msg: &str) {
        let top_limit = viewport.top() + px(FIND_BAR_TOP_CLEARANCE_PX);
        let bottom_limit = viewport.bottom() - px(FIND_BAR_BOTTOM_CLEARANCE_PX);
        assert!(
            rect.top() >= top_limit && rect.bottom() <= bottom_limit,
            "{msg}"
        );
    }

    #[gpui::test]
    async fn debounced_find_and_streaming_throttle_defer_row_snapshots_until_timer_fires(
        cx: &mut TestAppContext,
    ) {
        init_env(cx);
        let chat_id = ChatId::from("chat-find-debounce");

        let snapshot = snapshot_of(
            &chat_id,
            ChatPhase::Prompting,
            vec![
                user_item("u1", 1, "Find needle here", 1_000),
                assistant_item("a1", 1, "Initial needle reply", true, 1_100),
            ],
        );

        let view = cx.new(|cx| {
            let mut view = ChatView::new(
                chat_id.clone(),
                "Test",
                ChatWidthPreference::Comfortable,
                cx,
            );
            view.apply_snapshot(snapshot, cx);

            view
        });

        // 1. Debounced query change must not scan rows before the debounce delay elapses.
        view.update(cx, |view, cx| {
            view.find.open = true;
            view.set_find_query_debounced("needle".to_string(), cx);

            assert_eq!(
                view.find.row_input_cache.len(),
                0,
                "row snapshot must not run before debounce timer fires"
            );
            assert!(view.find.pending_delayed_action.is_some());
        });

        // Closing before debounce completes cancels without ever scanning rows.
        view.update(cx, |view, cx| view.close_find(cx));
        cx.background_executor
            .advance_clock(FIND_INPUT_DEBOUNCE + Duration::from_millis(10));
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |v, _| v.find.row_input_cache.len()), 0);

        // 2. Re-open and let debounce expire: rows snapshot once and index both matches.
        view.update(cx, |view, cx| {
            view.find.open = true;
            view.find.query.clear();
            view.set_find_query_debounced("needle".to_string(), cx);
        });

        cx.background_executor
            .advance_clock(FIND_INPUT_DEBOUNCE + Duration::from_millis(10));
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |v, _| v.find_match_count()), 2);

        // 3. Streaming updates during the throttle window keep a single pending throttle task.
        view.update(cx, |view, cx| {
            view.apply_patches_batch(&[append_patch(&chat_id, 1, 2, "a1", " extra needle")], cx);
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            view.schedule_find_index_if_stale(false, cx);
            assert!(view.find.pending_delayed_action.is_some());
        });
        let seq_before_second_frame = view.read_with(cx, |v, _| v.find.search_seq);
        cx.background_executor
            .advance_clock(Duration::from_millis(40));

        view.update(cx, |view, cx| {
            view.apply_patches_batch(&[append_patch(&chat_id, 2, 3, "a1", " fourth needle")], cx);
        });
        cx.run_until_parked();

        view.update(cx, |view, cx| {
            view.schedule_find_index_if_stale(false, cx);
            assert_eq!(
                view.find.search_seq, seq_before_second_frame,
                "pending throttled find must not be cancelled and starved by subsequent frames"
            );
        });

        cx.background_executor
            .advance_clock(STREAM_REINDEX_THROTTLE);
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |v, _| v.find_match_count()), 4);
    }

    #[gpui::test]
    async fn find_after_collapsed_code_table_mermaid_and_math_records_active_rect_without_shift(
        cx: &mut TestAppContext,
    ) {
        use crate::markdown::{INITIAL_VISIBLE_CODE_LINES, INITIAL_VISIBLE_TABLE_ROWS};
        use crate::math::clear_math_cache;

        init_env(cx);
        cx.update(clear_math_cache);
        let chat_id = ChatId::from("chat-find-mixed-blocks");
        let (view, visual_cx) = mount_window_view(cx, &chat_id);

        let mut md = String::from("```rust\nlet needle_head = 1;\n");

        for i in 0..INITIAL_VISIBLE_CODE_LINES {
            md.push_str(&format!("let filler_{i} = {i};\n"));
        }

        md.push_str("let needle_hidden_code = 2;\n```\n\n| ColA | ColB |\n| --- | --- |\n");
        md.push_str("| row0 | needle_table_vis |\n");

        for i in 1..=INITIAL_VISIBLE_TABLE_ROWS {
            md.push_str(&format!("| row{i} | filler_{i} |\n"));
        }

        md.push_str("| row_hidden | needle_table_hidden |\n\n");
        md.push_str("```mermaid\nflowchart LR\nA[needle_mermaid] --> B[End]\n```\n\n");
        md.push_str("```html\n<div>needle_html_preview</div>\n```\n\n");
        md.push_str("$$\n\\text{needle} + x\n$$\n\n");
        md.push_str("Trailing paragraph with needle_trailing.");

        let snapshot = snapshot_of(
            &chat_id,
            ChatPhase::Ready,
            vec![assistant_item("a-mixed", 1, md, false, 1_000)],
        );

        view.update(visual_cx, |view, cx| {
            view.apply_snapshot(snapshot, cx);
            // Put the closed ```html block (block_idx 3) in Preview mode before searching.
            view.disclosures
                .markdown_view_toggles
                .insert(SharedString::new_static("assistant-a-mixed-md-html-3"));
            cx.notify();
        });

        pump_frames(visual_cx, 4, 20);
        open_and_search(&view, visual_cx, "needle", 4, 20);

        // 8 matches: code head, code hidden, table visible, table hidden, mermaid, html preview,
        // math, trailing paragraph.
        assert_eq!(view.read_with(visual_cx, |v, _| v.find_match_count()), 8);

        // 1. Jump straight to the trailing paragraph (index 7): zero drift.
        activate_and_pump(&view, visual_cx, 7, 4);
        let trailing_rect = view
            .read_with(visual_cx, |v, _| v.find.active_rect.get())
            .expect("trailing paragraph match must produce active_rect without ordinal shift");
        let viewport = view.read_with(visual_cx, |v, _| v.viewport_bounds());
        assert!(
            trailing_rect.top() >= viewport.top() && trailing_rect.bottom() <= viewport.bottom(),
            "trailing match ({trailing_rect:?}) must be scrolled into viewport ({viewport:?})"
        );

        // 2. Jump to hidden match inside collapsed code block (index 1).
        let seq_before_expand = view.read_with(visual_cx, |v, _| v.find.search_seq);
        activate_and_pump(&view, visual_cx, 1, 3);

        assert_eq!(
            view.read_with(visual_cx, |v, _| v.find.search_seq),
            seq_before_expand,
            "expanding a collapsed code block must not trigger redundant find re-indexing"
        );
        assert!(
            view.read_with(visual_cx, |v, _| v.find.active_rect.get())
                .is_some(),
            "newly expanded code block match must immediately highlight and report active_rect"
        );

        // 3. Jump to Mermaid match (index 4): stays in Diagram mode and reports card rect.
        activate_and_pump(&view, visual_cx, 4, 4);
        let mermaid_rect = view
            .read_with(visual_cx, |v, _| v.find.active_rect.get())
            .expect("Mermaid diagram match must record card bounds to active_rect");

        assert!(
            !view.read_with(visual_cx, |v, _| v
                .disclosures
                .markdown_view_toggles
                .contains(&SharedString::new_static("assistant-a-mixed-mermaid-2"))),
            "Mermaid hit must stay in Diagram mode instead of flipping to raw code"
        );

        let mermaid_card = visual_cx
            .debug_bounds("assistant-a-mixed-mermaid-card-2")
            .expect("mermaid card bounds");

        assert!(
            (mermaid_rect.left() - mermaid_card.left()).abs() <= px(2.0)
                && (mermaid_rect.top() - mermaid_card.top()).abs() <= px(2.0)
                && (mermaid_rect.right() - mermaid_card.right()).abs() <= px(2.0)
                && (mermaid_rect.bottom() - mermaid_card.bottom()).abs() <= px(2.0),
            "mermaid active_rect ({mermaid_rect:?}) must align with mermaid card ({mermaid_card:?})"
        );

        // 4 & 5. HTML Preview (index 5) and MathBlock (index 6) report card/source bounds.
        for (idx, msg) in [
            (
                5,
                "HTML preview block match must report card bounds to active_rect",
            ),
            (
                6,
                "display math block match must report bounds to active_rect",
            ),
        ] {
            activate_and_pump(&view, visual_cx, idx, 4);
            assert!(
                view.read_with(visual_cx, |v, _| v.find.active_rect.get())
                    .is_some(),
                "{msg}"
            );
        }

        // Idle stability: zero extra redraws once settled.
        assert_idle_renders(&view, visual_cx);
        visual_cx.update(|_, cx| clear_math_cache(cx));
    }

    #[gpui::test]
    async fn find_in_collapsed_work_group_expands_semantic_group_and_keeps_find_focus(
        cx: &mut TestAppContext,
    ) {
        init_env(cx);
        let chat_id = ChatId::from("chat-find-work-group");
        let focus_composer_count = Rc::new(Cell::new(0usize));
        let (view, visual_cx) = mount_window_view(cx, &chat_id);

        let focus_counter = Rc::clone(&focus_composer_count);

        let _sub = visual_cx.update(|_window, cx| {
            cx.subscribe(&view, move |_view, event: &ChatViewEvent, _cx| {
                if matches!(event, ChatViewEvent::FocusComposer) {
                    focus_counter.set(focus_counter.get() + 1);
                }
            })
        });

        let shared_thought_text = "Inspecting needle_wg in first group";

        let snapshot = snapshot_of(
            &chat_id,
            ChatPhase::Ready,
            vec![
                thought_item("th-1", 1, shared_thought_text, 1_000),
                TranscriptItem::ToolCall(Box::new(ToolCallItem {
                    id: TranscriptItemId::from("tc-1"),
                    turn: 1,
                    tool_call_id: ToolCallId::from("call-1"),
                    name: "bash".to_string(),
                    title: "cargo test".to_string(),
                    tool_type: ToolCallType::Execute,
                    status: ToolCallStatus::Completed,
                    locations: Vec::new(),
                    input_text: Some("echo test".to_string()),
                    output_text: Some(shared_thought_text.to_string()),
                    exit_code: Some(0),
                    diffs: None,
                    images: None,
                    html_render: None,
                    input_summary: None,
                    local_image_paths: None,
                    mcp_target: None,
                    is_internal_progress: false,
                    focus_label: None,
                    created_at_ms: 1_050,
                })),
                thought_item("th-2", 1, "Second semantic group needle_wg hit", 1_100),
            ],
        );

        view.update(visual_cx, |view, cx| view.apply_snapshot(snapshot, cx));
        pump_frames(visual_cx, 3, 20);
        open_and_search(&view, visual_cx, "needle_wg", 4, 20);
        assert_eq!(view.read_with(visual_cx, |v, _| v.find_match_count()), 2);

        let (work_key, sg0_id, sg1_id) = view.read_with(visual_cx, |v, _| {
            (
                v.find.matches[0]
                    .expand_work_group
                    .clone()
                    .expect("work_group key"),
                v.find.matches[0]
                    .expand_semantic_group
                    .clone()
                    .expect("sg0 id"),
                v.find.matches[1]
                    .expand_semantic_group
                    .clone()
                    .expect("sg1 id"),
            )
        });

        view.read_with(visual_cx, |v, _| {
            let is_open = |k, s: &SharedString| v.disclosures.animated.is_kind_open(k, s.as_ref());
            assert!(is_open(DisclosureKind::WorkGroup, &work_key));
            assert!(is_open(DisclosureKind::SemanticGroup, &sg0_id));
            assert!(!is_open(DisclosureKind::SemanticGroup, &sg1_id));
            assert!(v.find.active_rect.get().is_some());
        });

        assert_eq!(
            focus_composer_count.get(),
            0,
            "find-triggered WorkGroup expansion must not emit FocusComposer"
        );

        let find_focused = visual_cx.update(|window, cx| {
            view.read(cx)
                .find
                .input
                .as_ref()
                .expect("find input")
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        });
        assert!(find_focused, "FindBar input must retain keyboard focus");

        // Collapse sg0 and jump to Match 1 in sg1.
        view.update(visual_cx, |view, cx| {
            view.disclosures
                .animated
                .close_kind_immediately(DisclosureKind::SemanticGroup, sg0_id.as_ref());
            view.find_next(cx);
        });

        pump_frames(visual_cx, 4, 20);

        view.read_with(visual_cx, |v, _| {
            assert_eq!(v.find.active_index, Some(1));
            assert!(
                v.disclosures
                    .animated
                    .is_kind_open(DisclosureKind::SemanticGroup, sg1_id.as_ref())
            );
            assert!(
                v.find.active_rect.get().is_some(),
                "match in second semantic_group must highlight even when first group is collapsed"
            );
        });

        assert_eq!(focus_composer_count.get(), 0);
    }

    #[gpui::test]
    async fn find_centers_tall_reply_in_correct_direction_and_cancels_smooth_scroll(
        cx: &mut TestAppContext,
    ) {
        init_env(cx);
        let chat_id = ChatId::from("chat-find-centering");
        let (view, visual_cx) = mount_window_view(cx, &chat_id);

        let mut items = vec![assistant_item(
            "a-top",
            1,
            "Top message with target_needle.",
            false,
            1_000,
        )];

        for turn in 2..=18u32 {
            items.push(assistant_item(
                &format!("a-fill-{turn}"),
                turn,
                format!(
                    "Filler turn {turn}\n\nParagraph A for turn {turn}.\n\nParagraph B for turn {turn}."
                ),
                false,
                1_000 + u64::from(turn) * 100,
            ));
        }

        let mut tall = String::from("Tall start target_needle_0.\n\n");

        for i in 0..35 {
            tall.push_str(&format!("Tall spacer paragraph {i} with padding text.\n\n"));
        }

        tall.push_str("Tall mid first target_needle_1.\n\nTall mid second target_needle_2.\n\n");

        for i in 35..70 {
            tall.push_str(&format!("Tall spacer paragraph {i} with padding text.\n\n"));
        }

        tall.push_str("Tall end target_needle_3.");
        items.push(assistant_item("a-tall", 19, tall, false, 5_000));

        let snapshot = snapshot_of(&chat_id, ChatPhase::Ready, items);
        view.update(visual_cx, |view, cx| view.apply_snapshot(snapshot, cx));

        pump_frames(visual_cx, 4, 20);
        open_and_search(&view, visual_cx, "target_needle", 6, 25);
        assert_eq!(view.read_with(visual_cx, |v, _| v.find_match_count()), 5);

        for expected_idx in 0..5usize {
            if expected_idx > 0 {
                view.update(visual_cx, |view, cx| view.find_next(cx));
                pump_frames(visual_cx, 25, 25);
            }

            let (active_idx, rect, viewport, center_done, scroll_top, item0_bounds, target_row) =
                view.read_with(visual_cx, |v, _| {
                    let row_ix = v.find.matches[expected_idx].row_index;

                    (
                        v.find.active_index,
                        v.find.active_rect.get(),
                        v.viewport_bounds(),
                        v.find.center_state.is_none(),
                        v.list_state.logical_scroll_top(),
                        v.list_state.bounds_for_item(row_ix),
                        row_ix,
                    )
                });
            assert_eq!(active_idx, Some(expected_idx));

            let rect = rect.unwrap_or_else(|| {
                panic!(
                    "match {expected_idx} (row {target_row}) must render and populate active_rect; scroll_top={scroll_top:?}, target_bounds={item0_bounds:?}, viewport={viewport:?}, center_done={center_done}"
                )
            });

            assert!(
                rect.top() >= viewport.top() && rect.bottom() <= viewport.bottom(),
                "match {expected_idx} ({rect:?}) must lie inside viewport ({viewport:?})"
            );
            assert!(
                center_done,
                "match {expected_idx} centering must settle cleanly without looping"
            );

            if matches!(expected_idx, 2 | 3) {
                assert_within_clearance(
                    rect,
                    viewport,
                    &format!("interior match {expected_idx} ({rect:?}) must stay within clearance"),
                );
            }
        }

        // Step backwards while injecting a stale smooth scroll toward row 0.
        view.update(visual_cx, |view, cx| view.find_prev(cx));
        pump_frames(visual_cx, 6, 25);

        view.update(visual_cx, |view, cx| {
            view.list_state.scroll_to_smooth(ListOffset {
                item_ix: 0,
                offset_in_item: px(0.0),
            });
            view.find_prev(cx);
        });

        pump_frames(visual_cx, 12, 25);

        let (mid1_rect, viewport) = view.read_with(visual_cx, |v, _| {
            assert_eq!(v.find.active_index, Some(2));

            (
                v.find
                    .active_rect
                    .get()
                    .expect("mid 1 match must stay rendered after cancelling smooth scroll"),
                v.viewport_bounds(),
            )
        });

        assert_within_clearance(
            mid1_rect,
            viewport,
            &format!(
                "mid 1 match ({mid1_rect:?}) must remain centered after cancelling stale smooth scroll"
            ),
        );

        assert_idle_renders(&view, visual_cx);
    }
}
