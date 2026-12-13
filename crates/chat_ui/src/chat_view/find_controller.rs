//! In-conversation FindBar state, match indexing, keyboard navigation, and viewport centering.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, AppContext, Bounds, Context, Entity, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ListOffset, OperatingSystem, ParentElement, Pixels, SharedString,
    Subscription, Window, div, px,
};
use nmd_i18n::{tr, translate_in_app};
use nmd_ui::{ActiveTheme, FindBar, TextInputEvent, TextInputView};

use super::{ChatView, ChatViewEvent};
use crate::chat_find::{ChatFindMatch, FindNeedle, collect_row_find_matches};
use crate::selection::FindHighlightSpec;

const MAX_PREFILL_SELECTION_CHARS: usize = 120;
const FIND_BAR_TOP_CLEARANCE_PX: f32 = 56.0;
const FIND_BAR_BOTTOM_CLEARANCE_PX: f32 = 32.0;
const STREAM_REINDEX_THROTTLE: Duration = Duration::from_millis(180);

pub(super) struct ChatFindState {
    pub open: bool,
    pub input: Option<Entity<TextInputView>>,
    pub input_sub: Option<Subscription>,
    pub query: String,
    pub query_lower: String,
    pub case_sensitive: bool,
    pub matches: Vec<ChatFindMatch>,
    pub active_index: Option<usize>,
    pub indexed_generation: u64,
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
            active_index: None,
            indexed_generation: u64::MAX,
            last_stream_index_at: None,
            pending_center: false,
            earlier_match_count: 0,
            loading_earlier_match: false,
            pending_jump_earlier_after_prepend: false,
            active_rect: Rc::new(Cell::new(None)),
        }
    }
}

impl ChatFindState {
    fn needle(&self) -> FindNeedle<'_> {
        let lowered = (!self.case_sensitive).then_some(self.query_lower.as_str());

        FindNeedle::new(&self.query, lowered, self.case_sensitive)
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

        if !was_open {
            let selected = self.selected_text();
            let trimmed = selected.trim();

            if !trimmed.is_empty()
                && !trimmed.contains('\n')
                && trimmed.chars().count() <= MAX_PREFILL_SELECTION_CHARS
            {
                let next_query = trimmed.to_string();

                input.update(cx, |view, cx| {
                    view.set_text(next_query.clone(), window, cx);
                });

                self.find.query_lower = next_query.to_lowercase();
                self.find.query = next_query;
            }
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

        self.find.active_rect.set(None);

        cx.emit(ChatViewEvent::FocusComposer);
        cx.notify();
    }

    pub fn set_find_query(&mut self, query: impl Into<String>, cx: &mut Context<Self>) {
        let next = query.into();

        if self.find.query == next {
            return;
        }

        self.find.query_lower = next.to_lowercase();
        self.find.query = next;
        self.find.earlier_match_count = 0;
        self.find.loading_earlier_match = false;
        self.find.pending_jump_earlier_after_prepend = false;

        self.rebuild_find_matches(true, cx);
        self.emit_find_query_changed(cx);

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
        self.sync_find_index_if_stale(true);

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
        self.sync_find_index_if_stale(true);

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

            self.rebuild_find_matches(false, cx);

            if should_jump && !self.find.matches.is_empty() {
                let added = self.find.matches.len().saturating_sub(prev_len);

                let target_idx = if added > 0 { added - 1 } else { 0 };

                self.activate_find_match(target_idx, cx);
            }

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

    pub(super) fn sync_find_index_if_stale(&mut self, force: bool) {
        if !self.find.open || self.find.indexed_generation == self.rows_generation {
            return;
        }

        if !force
            && self.is_turn_active()
            && let Some(last) = self.find.last_stream_index_at
            && last.elapsed() < STREAM_REINDEX_THROTTLE
        {
            return;
        }

        let prev_anchor = self
            .find
            .active_index
            .and_then(|idx| self.find.matches.get(idx))
            .map(|m| (m.row_key.clone(), m.ordinal_in_row));

        let needle = self.find.needle();

        self.find.matches = collect_row_find_matches(
            self.grouper.rows(),
            &self.expanded_code_blocks,
            &self.expanded_work_groups,
            needle,
        );

        self.find.indexed_generation = self.rows_generation;

        self.find.last_stream_index_at = self.is_turn_active().then(Instant::now);

        if self.find.matches.is_empty() {
            self.find.active_index = None;

            return;
        }

        self.find.active_index = prev_anchor
            .and_then(|(key, ordinal)| {
                self.find
                    .matches
                    .iter()
                    .position(|m| m.row_key == key && m.ordinal_in_row == ordinal)
            })
            .or(Some(0));
    }

    pub(super) fn find_highlight_for_row(
        &self,
        row_index: usize,
        cx: &App,
    ) -> Option<FindHighlightSpec<'_>> {
        if !self.find.open || self.find.query.is_empty() {
            return None;
        }

        let theme = cx.theme();

        let active_ordinal_in_row = self
            .find
            .active_index
            .and_then(|idx| self.find.matches.get(idx))
            .and_then(|m| (m.row_index == row_index).then_some(m.ordinal_in_row));

        Some(FindHighlightSpec {
            needle: self.find.needle(),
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

        let bar = FindBar::new("chat-find-bar", input)
            .counter_text(counter_text)
            .case_sensitive(self.find.case_sensitive)
            .match_case_tooltip(tr!(cx, "chat.find_match_case"))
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

        Some(
            div()
                .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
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
                .child(bar)
                .into_any_element(),
        )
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
                    this.set_find_query(value.to_string(), cx);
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
        let needle = self.find.needle();

        self.find.matches = collect_row_find_matches(
            self.grouper.rows(),
            &self.expanded_code_blocks,
            &self.expanded_work_groups,
            needle,
        );

        self.find.indexed_generation = self.rows_generation;
        self.find.last_stream_index_at = None;

        if self.find.matches.is_empty() {
            self.find.active_index = None;
            self.find.pending_center = false;

            return;
        }

        if scroll_to_first {
            self.activate_find_match(0, cx);
        } else {
            let clamped = self
                .find
                .active_index
                .unwrap_or(0)
                .min(self.find.matches.len().saturating_sub(1));

            self.find.active_index = Some(clamped);
        }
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

            self.sync_find_index_if_stale(true);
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
