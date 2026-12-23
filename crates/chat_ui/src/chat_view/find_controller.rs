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

use super::{ChatView, ChatViewEvent};
use crate::chat_find::{ChatFindMatch, FindRowInputCache, RowFindHighlights, compute_find_index};
use crate::selection::FindHighlightSpec;

const MAX_PREFILL_SELECTION_CHARS: usize = 120;
const FIND_BAR_TOP_CLEARANCE_PX: f32 = 56.0;
const FIND_BAR_BOTTOM_CLEARANCE_PX: f32 = 32.0;
const FIND_INPUT_DEBOUNCE: Duration = Duration::from_millis(60);
const STREAM_REINDEX_THROTTLE: Duration = Duration::from_millis(180);

#[derive(Clone, Copy, Debug)]
pub(super) enum FindPostAction {
    PreserveAnchor,
    ActivateFirst,
    JumpToNewlyPrepended { prev_match_count: usize },
}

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
    pub pending_center: bool,
    pub earlier_match_count: usize,
    pub loading_earlier_match: bool,
    pub pending_jump_earlier_after_prepend: bool,
    pub active_rect: Rc<Cell<Option<Bounds<Pixels>>>>,
}

impl Default for ChatFindState {
    fn default() -> Self {
        Self {
            open: false,
            input: None,
            input_sub: None,
            query: String::new(),
            query_lower: String::new(),
            case_sensitive: false,
            matches: Vec::new(),
            row_highlights: FxHashMap::default(),
            active_index: None,
            indexed_generation: u64::MAX,
            in_flight_generation: None,
            pending_delayed_action: None,
            pending_delayed_query_emit: false,
            search_seq: 0,
            search_task: None,
            row_input_cache: FindRowInputCache::default(),
            last_stream_index_at: None,
            pending_center: false,
            earlier_match_count: 0,
            loading_earlier_match: false,
            pending_jump_earlier_after_prepend: false,
            active_rect: Rc::new(Cell::new(None)),
        }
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
        self.find.pending_center = false;
        self.find.loading_earlier_match = false;
        self.find.pending_jump_earlier_after_prepend = false;
        self.find.search_seq = self.find.search_seq.wrapping_add(1);
        self.find.in_flight_generation = None;
        self.find.pending_delayed_action = None;
        self.find.pending_delayed_query_emit = false;
        self.find.search_task = None;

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
        self.find.earlier_match_count = 0;
        self.find.loading_earlier_match = false;
        self.find.pending_jump_earlier_after_prepend = false;
        self.find.indexed_generation = u64::MAX;

        if self.find.query.is_empty() {
            self.rebuild_find_matches(true, cx);
            self.emit_find_query_changed(cx);
        } else if delay.is_some() {
            self.find.last_stream_index_at = None;

            self.schedule_find_index(FindPostAction::ActivateFirst, delay, true, cx);
        } else {
            self.rebuild_find_matches(true, cx);
            self.emit_find_query_changed(cx);
        }

        cx.notify();
    }

    pub fn toggle_find_case(&mut self, cx: &mut Context<Self>) {
        self.find.case_sensitive = !self.find.case_sensitive;
        self.find.earlier_match_count = 0;
        self.find.loading_earlier_match = false;
        self.find.pending_jump_earlier_after_prepend = false;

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

        let next_idx = match self.find.active_index {
            Some(current) => (current + 1) % count,
            None => 0,
        };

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
                before_index: self.cursor.start_index,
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
            let prev_len = self.find.matches.len();

            let action = if should_jump {
                FindPostAction::JumpToNewlyPrepended {
                    prev_match_count: prev_len,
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

            input.update(cx, |view, cx| {
                view.set_placeholder(placeholder, cx);
            });
        }
    }

    pub(super) fn clear_find_pending_center(&mut self) {
        self.find.pending_center = false;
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

        if self.find.indexed_generation == self.rows_generation {
            return;
        }

        if self.find.query.is_empty() {
            self.find.matches.clear();
            self.find.row_highlights.clear();

            self.find.active_index = None;
            self.find.indexed_generation = self.rows_generation;
            self.find.in_flight_generation = None;
            self.find.pending_delayed_action = None;
            self.find.pending_delayed_query_emit = false;
            self.find.search_task = None;

            return;
        }

        if !force
            && (self.find.in_flight_generation == Some(self.rows_generation)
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

        let active_ordinal_in_row = self
            .find
            .active_index
            .and_then(|idx| self.find.matches.get(idx))
            .and_then(|m| (m.row_index == row_index).then_some(m.ordinal_in_row));

        Some(FindHighlightSpec {
            row_highlights,
            active_ordinal_in_row,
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
        if !self.find.pending_center {
            return;
        }

        self.find.pending_center = false;

        let top_limit = viewport_bounds.top() + px(FIND_BAR_TOP_CLEARANCE_PX);
        let bottom_limit = viewport_bounds.bottom() - px(FIND_BAR_BOTTOM_CLEARANCE_PX);

        if match_rect.top() < top_limit || match_rect.bottom() > bottom_limit {
            let desired_y = viewport_bounds.top() + viewport_bounds.size.height * 0.4;
            let delta = match_rect.center().y - desired_y;

            self.scrolling_to_bottom = false;

            self.list_state.scroll_by(-delta);

            cx.notify();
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
        } else if loaded_count == 0 && earlier_count > 0 {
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
                let key = event.keystroke.key.as_str();
                let mods = event.keystroke.modifiers;

                if key == "enter" && mods.shift {
                    cx.stop_propagation();
                    this.find_prev(cx);

                    return;
                }

                if this.handle_find_shortcut_key(event, cx) {
                    cx.stop_propagation();
                }
            }))
            .on_toggle_case(cx.listener(|this, _, _window, cx| {
                this.toggle_find_case(cx);
            }))
            .on_prev(cx.listener(|this, _, _window, cx| {
                this.find_prev(cx);
            }))
            .on_next(cx.listener(|this, _, _window, cx| {
                this.find_next(cx);
            }))
            .on_close(cx.listener(|this, _, _window, cx| {
                this.close_find(cx);
            }));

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
                TextInputEvent::Submit(_) => {
                    this.find_next(cx);
                }
                TextInputEvent::Escape => {
                    this.close_find(cx);
                }
            },
        );

        self.find.input = Some(input.clone());
        self.find.input_sub = Some(sub);

        input
    }

    fn rebuild_find_matches(&mut self, scroll_to_first: bool, cx: &mut Context<Self>) {
        if self.find.query.is_empty() {
            self.find.search_seq = self.find.search_seq.wrapping_add(1);
            self.find.in_flight_generation = None;
            self.find.pending_delayed_action = None;
            self.find.pending_delayed_query_emit = false;
            self.find.search_task = None;

            self.find.matches.clear();
            self.find.row_highlights.clear();

            self.find.active_index = None;
            self.find.pending_center = false;
            self.find.indexed_generation = self.rows_generation;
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

            let target_gen = self.rows_generation;
            let query = self.find.query.clone();
            let query_lower = self.find.query_lower.clone();
            let case_sensitive = self.find.case_sensitive;

            let snapshot = self.find.row_input_cache.snapshot(
                self.grouper.rows(),
                &self.expanded_code_blocks,
                &self.expanded_work_groups,
            );

            self.find.in_flight_generation = Some(target_gen);

            Some((target_gen, query, query_lower, case_sensitive, snapshot))
        } else {
            self.find.in_flight_generation = None;
            self.find.pending_delayed_action = Some(post_action);
            self.find.pending_delayed_query_emit |= emit_query_on_fire;

            None
        };

        self.find.search_task = Some(cx.spawn(async move |this, cx| {
            let (target_gen, query, query_lower, case_sensitive, snapshot) =
                if let Some(prepared) = immediate {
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

                            let target_gen = this.rows_generation;
                            let query = this.find.query.clone();
                            let query_lower = this.find.query_lower.clone();
                            let case_sensitive = this.find.case_sensitive;

                            let snapshot = this.find.row_input_cache.snapshot(
                                this.grouper.rows(),
                                &this.expanded_code_blocks,
                                &this.expanded_work_groups,
                            );

                            this.find.in_flight_generation = Some(target_gen);

                            Some((target_gen, query, query_lower, case_sensitive, snapshot))
                        })
                        .ok()
                        .flatten();

                    let Some(prepared) = captured else {
                        return;
                    };

                    prepared
                };

            let result =
                cx.background_executor()
                    .spawn(async move {
                        compute_find_index(snapshot, &query, &query_lower, case_sensitive)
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
                    .map(|m| (m.row_key.clone(), m.ordinal_in_row));

                this.find.matches = result.matches;
                this.find.row_highlights = result.row_highlights;

                if this.find.matches.is_empty() {
                    this.find.active_index = None;
                    this.find.pending_center = false;

                    cx.notify();

                    return;
                }

                match post_action {
                    FindPostAction::ActivateFirst => {
                        this.activate_find_match(0, cx);
                    }
                    FindPostAction::JumpToNewlyPrepended { prev_match_count } => {
                        let added = this.find.matches.len().saturating_sub(prev_match_count);

                        let target_idx = if added > 0 { added - 1 } else { 0 };

                        this.activate_find_match(target_idx, cx);
                    }
                    FindPostAction::PreserveAnchor => {
                        this.find.active_index = prev_anchor
                            .and_then(|(key, ordinal)| {
                                this.find
                                    .matches
                                    .iter()
                                    .position(|m| m.row_key == key && m.ordinal_in_row == ordinal)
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

        let mut expanded_any = false;

        if let Some(code_key) = &target.expand_code_block
            && self.expanded_code_blocks.insert(code_key.clone())
        {
            self.remeasure_row_by_prefix(code_key);

            expanded_any = true;
        }

        if let Some(work_key) = &target.expand_work_group
            && !self.expanded_work_groups.is_open(work_key)
        {
            self.toggle_work_group(work_key.clone(), cx);

            expanded_any = true;
        }

        if expanded_any {
            self.rows_generation = self.rows_generation.wrapping_add(1);

            self.schedule_find_index(FindPostAction::PreserveAnchor, None, false, cx);
        }

        self.pinned_jump_turn = None;
        self.scrolling_to_bottom = false;
        self.find.pending_center = true;

        self.find.active_rect.set(None);

        self.list_state.scroll_to_smooth(ListOffset {
            item_ix: target.row_index,
            offset_in_item: px(0.0),
        });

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
            before_index: self.cursor.start_index,
        });
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui::{AppContext as _, TestAppContext, WindowAppearance};
    use nmd_base::id::{ChatId, TranscriptItemId};
    use nmd_i18n::{ResolvedLocale, UiLocale};
    use nmd_protocol::chat::{
        AssistantMessageItem, ChatPatch, ChatPhase, ChatSnapshot, TranscriptItem, UserMessageItem,
        ViewCursor, ViewOp, ViewSlots,
    };
    use nmd_protocol::state::ChatWidthPreference;

    use super::{ChatView, FIND_INPUT_DEBOUNCE, STREAM_REINDEX_THROTTLE};

    fn init_env(cx: &mut TestAppContext) {
        cx.update(|cx| {
            nmd_ui::init(cx, WindowAppearance::Light);
            UiLocale::init(cx, ResolvedLocale::En);
        });
    }

    #[gpui::test]
    async fn debounced_find_and_streaming_throttle_defer_row_snapshots_until_timer_fires(
        cx: &mut TestAppContext,
    ) {
        init_env(cx);

        let chat_id = ChatId::from("chat-find-debounce");

        let snapshot = ChatSnapshot {
            chat_id: chat_id.clone(),
            cursor: ViewCursor {
                revision: 1,
                start_index: 0,
                end_index: 2,
                total_items: 2,
            },
            items: vec![
                TranscriptItem::UserMessage(Box::new(UserMessageItem {
                    id: TranscriptItemId::from("u1"),
                    turn: 1,
                    text: "Find needle here".to_string(),
                    attachments: Vec::new(),
                    references: None,
                    created_at_ms: 1_000,
                })),
                TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                    id: TranscriptItemId::from("a1"),
                    turn: 1,
                    text: "Initial needle reply".to_string(),
                    images: None,
                    async_questions: None,
                    streaming: true,
                    created_at_ms: 1_100,
                })),
            ],
            slots: ViewSlots {
                phase: ChatPhase::Prompting,
                ..Default::default()
            },
        };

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
        view.update(cx, |view, cx| {
            view.close_find(cx);
        });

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

        // 3. Streaming updates during the throttle window must keep a single pending throttle
        // task alive (not starve or re-snapshot on every frame) and pick up all new matches once.
        view.update(cx, |view, cx| {
            view.apply_patches_batch(
                &[ChatPatch {
                    chat_id: chat_id.clone(),
                    from_revision: 1,
                    to_revision: 2,
                    ops: vec![ViewOp::AppendText {
                        item_id: TranscriptItemId::from("a1"),
                        delta: " extra needle".to_string(),
                    }],
                }],
                cx,
            );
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
            view.apply_patches_batch(
                &[ChatPatch {
                    chat_id: chat_id.clone(),
                    from_revision: 2,
                    to_revision: 3,
                    ops: vec![ViewOp::AppendText {
                        item_id: TranscriptItemId::from("a1"),
                        delta: " fourth needle".to_string(),
                    }],
                }],
                cx,
            );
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
}
