//! Mouse/keyboard text selection, drag auto-scroll, link menus, and smart path resolution.

use std::mem;
use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    AppContext, Bounds, Context, Entity, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, SharedString, Window, px,
};
use nmd_base::path::{is_local_absolute_path, normalize_local_path, relative_path_within_root};
use nmd_ui::is_primary_modifier;

use crate::chat_view::{
    AUTO_SCROLL_EDGE_PX, AUTO_SCROLL_STEP_PX, CachedSelectionMeta, ChatView, ChatViewEvent,
    DRAG_SELECTION_THRESHOLD_PX, TranscriptPopupMenu, menu_dismiss_emit,
};
use crate::selection::{
    ASYNC_SELECTION_EXTRACT_ROW_THRESHOLD, DetectedTarget, MAX_SELECTION_TARGET_SCAN_CHARS,
    SelectionExtractionJob, TranscriptSelection, classify_markdown_href,
    detect_target_from_selection, extract_selected_text, extract_selected_text_prefix,
    has_non_whitespace_selection, selection_row_span,
};
use crate::selection_menu::{LinkMenuState, SelectionMenuAction, SelectionMenuCallbacks};

fn pointer_distance(a: Point<Pixels>, b: Point<Pixels>) -> f32 {
    f32::from(a.x - b.x).hypot(f32::from(a.y - b.y))
}

fn selection_extract_action(
    entity: &Entity<ChatView>,
    clear_after: bool,
    make_event: fn(SharedString) -> ChatViewEvent,
) -> SelectionMenuAction {
    let entity = entity.clone();

    Rc::new(move |_window, cx| {
        entity.update(cx, |this, cx| {
            this.extract_selected_text_for_action(cx, move |text, this, cx| {
                if clear_after {
                    this.clear_selection(cx);
                } else {
                    this.dismiss_floating_menus(cx);
                }

                cx.emit(make_event(text));
            });
        });
    })
}

impl ChatView {
    pub fn selected_text(&self) -> String {
        let Some(selection) = &self.selection.range else {
            return String::new();
        };

        extract_selected_text(
            self.transcript.grouper.rows(),
            selection,
            &self.disclosures.markdown_view_toggles,
            &self.disclosures.animated,
        )
    }

    /// Returns whether the active selection contains any non-whitespace character without
    /// concatenating the entire selection.
    pub fn has_non_whitespace_selection(&self) -> bool {
        let Some(selection) = self.selection.range.as_ref().filter(|s| !s.is_collapsed()) else {
            return false;
        };
        self.resolve_selection_meta(selection).0
    }

    /// Returns whether extracting the active selection should run on a background thread.
    pub fn selection_needs_async_extract(&self) -> bool {
        self.selection.range.as_ref().is_some_and(|selection| {
            selection_row_span(selection, self.transcript.grouper.rows().len())
                > ASYNC_SELECTION_EXTRACT_ROW_THRESHOLD
        })
    }

    /// Extracts a bounded single-line prefix of the active selection without scanning full text.
    pub(super) fn selected_text_prefix(&self, max_chars: usize) -> Option<String> {
        let selection = self.selection.range.as_ref()?;

        extract_selected_text_prefix(
            self.transcript.grouper.rows(),
            selection,
            &self.disclosures.markdown_view_toggles,
            &self.disclosures.animated,
            max_chars,
        )
    }

    /// Extracts the active selection for a user action, running on the background executor when
    /// the selection spans more than `ASYNC_SELECTION_EXTRACT_ROW_THRESHOLD` rows and verifying
    /// that selection, row generation, and disclosures are unchanged before invoking `on_ready`.
    pub fn extract_selected_text_for_action(
        &mut self,
        cx: &mut Context<Self>,
        on_ready: impl FnOnce(SharedString, &mut Self, &mut Context<Self>) + 'static,
    ) -> bool {
        let Some(selection) = self
            .selection
            .range
            .clone()
            .filter(|sel| !sel.is_collapsed())
        else {
            return false;
        };
        if !self.resolve_selection_meta(&selection).0 {
            return false;
        }

        let row_span = selection_row_span(&selection, self.transcript.grouper.rows().len());

        if row_span <= ASYNC_SELECTION_EXTRACT_ROW_THRESHOLD {
            let text = self.selected_text();
            if !text.is_empty() {
                on_ready(SharedString::from(text), self, cx);
                return true;
            }
            return false;
        }

        let Some(job) = SelectionExtractionJob::prepare(
            self.transcript.grouper.rows(),
            &selection,
            &self.disclosures.markdown_view_toggles,
            &self.disclosures.animated,
        ) else {
            return false;
        };

        self.selection.extract_seq = self.selection.extract_seq.wrapping_add(1);
        let seq = self.selection.extract_seq;
        let expected_gen = self.row_cache.rows_generation;
        let bg_task = cx.background_spawn(async move { job.run() });

        cx.spawn(async move |this, cx| {
            let extracted = bg_task.await;

            if extracted.is_empty() {
                return;
            }

            let _ = this.update(cx, |this, cx| {
                if this.selection.extract_seq != seq
                    || this.row_cache.rows_generation != expected_gen
                    || this.selection.range.as_ref() != Some(&selection)
                {
                    return;
                }

                on_ready(SharedString::from(extracted), this, cx);
            });
        })
        .detach();

        true
    }

    pub fn segment_bounds(&self, row_index: usize, segment_index: u32) -> Option<Bounds<Pixels>> {
        self.selection
            .registry
            .borrow()
            .segments()
            .iter()
            .find(|seg| seg.row_index == row_index && seg.id.segment_index == segment_index)
            .map(|seg| seg.bounds)
    }

    pub fn segment_range_bounds(
        &self,
        row_index: usize,
        segment_index: u32,
        byte_range: Range<usize>,
    ) -> Option<Bounds<Pixels>> {
        self.selection
            .registry
            .borrow()
            .segments()
            .iter()
            .find(|seg| seg.row_index == row_index && seg.id.segment_index == segment_index)
            .and_then(|seg| {
                seg.layout
                    .compute_range_rects(seg.text.as_ref(), byte_range)
                    .into_iter()
                    .next()
            })
    }

    pub fn link_bounds(&self, href_substr: &str) -> Option<Bounds<Pixels>> {
        let registry = self.selection.registry.borrow();

        for seg in registry.segments() {
            for (range, href) in &seg.links {
                if href.contains(href_substr)
                    && let Some(first) = seg
                        .layout
                        .compute_range_rects(seg.text.as_ref(), range.clone())
                        .first()
                        .copied()
                {
                    return Some(first);
                }
            }
        }

        None
    }

    pub fn clear_selection(&mut self, cx: &mut Context<Self>) {
        let changed = self.selection.range.take().is_some()
            || self.selection.menu_open
            || self.selection.popup_menu.take().is_some()
            || self.selection.dragging;
        self.selection.clear_drag();
        self.selection.menu_open = false;
        self.selection.invalidate_cache();

        if changed {
            cx.notify();
        }
    }

    /// Cancels an in-progress pointer drag if a child row action fired without stopping
    /// `MouseDown` propagation, preventing a subsequent `MouseUp` or `MouseMove` from
    /// turning the click into a phantom text selection.
    pub(super) fn cancel_pending_drag(&mut self, cx: &mut Context<Self>) {
        if !self.selection.dragging && self.selection.drag_origin.is_none() {
            return;
        }

        self.selection.clear_drag();

        if self
            .selection
            .range
            .as_ref()
            .is_some_and(TranscriptSelection::is_collapsed)
        {
            self.selection.clear_range_and_context();
            cx.notify();
        }
    }

    pub fn dismiss_floating_menus(&mut self, cx: &mut Context<Self>) {
        let changed = self.selection.menu_open || self.selection.popup_menu.take().is_some();
        self.selection.menu_open = false;
        if changed {
            cx.notify();
        }
    }

    pub(super) fn resolve_relative_path(&self, file_path: &str) -> Option<SharedString> {
        let root = self.workspace_root.as_deref()?;

        if let Some(rel) = relative_path_within_root(file_path, root) {
            return Some(SharedString::from(rel));
        }

        let normalized = normalize_local_path(file_path);

        if !normalized.is_empty() && !is_local_absolute_path(&normalized) {
            let clean = normalized.trim_start_matches("./");
            if !clean.is_empty() {
                return Some(SharedString::from(clean.to_string()));
            }
        }

        None
    }

    pub(super) fn resolve_full_path(&self, file_path: &str) -> SharedString {
        let normalized = normalize_local_path(file_path);

        if is_local_absolute_path(&normalized) {
            return SharedString::from(normalized);
        }

        if let Some(root) = self.workspace_root.as_deref() {
            let norm_root = normalize_local_path(root);
            let root_trimmed = norm_root.trim_end_matches(['/', '\\']);
            let clean = normalized.trim_start_matches("./");
            if !root_trimmed.is_empty() && !clean.is_empty() {
                return SharedString::from(format!("{root_trimmed}/{clean}"));
            }
        }

        SharedString::from(normalized)
    }

    fn dragged_past_threshold(&self, pos: Point<Pixels>) -> bool {
        self.selection
            .drag_origin
            .is_some_and(|origin| pointer_distance(pos, origin) > DRAG_SELECTION_THRESHOLD_PX)
    }

    fn dismiss_overlays_quiet(&mut self) -> bool {
        let had = self.selection.popup_menu.take().is_some() || self.selection.menu_open;
        self.selection.menu_open = false;
        had
    }

    fn finalize_drag_selection(
        &mut self,
        focus_composer_on_empty: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.has_non_whitespace_selection() {
            self.selection.menu_open = true;
            self.selection.clear_selection_context_menu();
            window.focus(&self.focus_handle, cx);
            cx.notify();
        } else {
            let cleared = self.selection.clear_range_and_context();

            if focus_composer_on_empty {
                cx.emit(ChatViewEvent::FocusComposer);
            }
            if cleared || focus_composer_on_empty {
                cx.notify();
            }
        }
    }

    pub(super) fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let had_overlay = self.dismiss_overlays_quiet();
        self.selection.auto_scroll_pointer.set(None);
        self.selection.auto_scroll_task = None;

        if event.click_count >= 2 {
            self.selection.clear_drag();

            let expanded = self
                .selection
                .registry
                .borrow()
                .expand_click_selection(event.position, event.click_count);

            if let Some(sel) = expanded {
                let has_text = self.resolve_selection_meta(&sel).0;
                self.selection.range = Some(sel);
                self.selection.menu_open = has_text;
                self.selection.extract_seq = self.selection.extract_seq.wrapping_add(1);
                window.focus(&self.focus_handle, cx);
                window.prevent_default();
                cx.notify();

                return;
            }
        }

        // Suppress GPUI's automatic `.track_focus` MouseDown focus transfer on
        // `chat-view-container` (and ancestor `MainView`) so plain clicks keep/restore
        // composer focus instead of bouncing focus onto `ChatView` before MouseUp.
        window.prevent_default();

        let hit = self
            .selection
            .registry
            .borrow()
            .hit_test_point(event.position);

        let had_selection = self.selection.range.take().is_some();
        self.selection.drag_origin = Some(event.position);
        self.selection.drag_primary_modifier =
            is_primary_modifier(event.modifiers, cx.platform_info().os);
        self.selection.dragging = hit.is_some();
        self.selection.range = hit.map(|pt| TranscriptSelection {
            anchor: pt.clone(),
            focus: pt,
        });

        if had_overlay || had_selection {
            cx.notify();
        }
    }

    pub(super) fn handle_right_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selection.clear_drag();

        let link_hit = self
            .selection
            .registry
            .borrow()
            .hit_test_link(event.position);

        if let Some((href, anchor_bounds)) = link_hit
            && let Some(target) = classify_markdown_href(href.as_ref())
        {
            cx.stop_propagation();
            window.focus(&self.focus_handle, cx);
            self.selection.menu_open = false;
            self.open_link_menu(target, anchor_bounds);
            cx.notify();
            return;
        }

        let in_active_selection = self.selection.range.as_ref().is_some_and(|sel| {
            !sel.is_collapsed()
                && self
                    .selection
                    .registry
                    .borrow()
                    .selection_anchor_bounds(sel)
                    .is_some_and(|bounds| bounds.contains(&event.position))
        });

        if in_active_selection && self.has_non_whitespace_selection() {
            cx.stop_propagation();
            window.focus(&self.focus_handle, cx);
            self.selection.menu_open = false;
            self.selection
                .set_popup(TranscriptPopupMenu::SelectionContext(event.position));
            cx.notify();

            return;
        }

        let had_overlay = self.dismiss_overlays_quiet();

        // Avoid `.track_focus` stealing focus on a non-selection/non-link right-click.
        window.prevent_default();

        if had_overlay {
            cx.notify();
        }
    }

    pub(super) fn open_link_menu(&mut self, target: DetectedTarget, anchor_bounds: Bounds<Pixels>) {
        let relative_path = match &target {
            DetectedTarget::LocalFile { file_path, .. } => {
                self.resolve_relative_path(file_path.as_ref())
            }
            DetectedTarget::ExternalUrl { .. } => None,
        };

        self.selection
            .set_popup(TranscriptPopupMenu::Link(LinkMenuState {
                target,
                relative_path,
                anchor_bounds,
            }));
    }

    pub(super) fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.selection.dragging {
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            self.finish_drag_on_released_move(window, cx);
            return;
        }
        if !self.dragged_past_threshold(event.position) {
            return;
        }

        self.update_drag_focus(event.position, cx);
        self.sync_drag_auto_scroll(event.position, cx);
    }

    pub(super) fn handle_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.selection.dragging && self.selection.drag_origin.is_none() {
            return;
        }

        self.finish_drag(
            event.position,
            is_primary_modifier(event.modifiers, cx.platform_info().os),
            window,
            cx,
        );
    }

    pub(super) fn handle_mouse_up_out(
        &mut self,
        event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.selection.dragging && self.selection.drag_origin.is_none() {
            return;
        }

        if self.selection.dragging && self.dragged_past_threshold(event.position) {
            self.finish_drag(
                event.position,
                is_primary_modifier(event.modifiers, cx.platform_info().os),
                window,
                cx,
            );

            return;
        }

        self.selection.clear_drag();

        if self.selection.clear_range_and_context() {
            cx.notify();
        }
    }

    /// Finalizes a drag when `MouseMove` reveals the left button is already released (for
    /// example, if `MouseUp` was consumed outside the window). Unlike `finish_drag`, this
    /// never moves `selection.focus` to the unpressed cursor position.
    fn finish_drag_on_released_move(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.selection.clear_drag();
        self.finalize_drag_selection(false, window, cx);
    }

    pub(super) fn update_drag_focus(&mut self, pos: Point<Pixels>, cx: &mut Context<Self>) -> bool {
        let Some(next_focus) = self.selection.registry.borrow().hit_test_point(pos) else {
            return false;
        };

        if let Some(selection) = self.selection.range.as_mut()
            && selection.focus != next_focus
        {
            selection.focus = next_focus;
            self.selection.menu_open = false;
            self.selection.clear_selection_context_menu();
            cx.notify();
            return true;
        }

        false
    }

    pub(super) fn sync_drag_auto_scroll(&mut self, pos: Point<Pixels>, cx: &mut Context<Self>) {
        let bounds = self.viewport.frame_probe.borrow().viewport_bounds;

        if bounds.size.height <= px(0.0) {
            return;
        }

        let near_edge = pos.y < bounds.top() + px(AUTO_SCROLL_EDGE_PX)
            || pos.y > bounds.bottom() - px(AUTO_SCROLL_EDGE_PX);

        if !near_edge {
            self.selection.auto_scroll_pointer.set(None);
            self.selection.auto_scroll_task = None;
            return;
        }

        self.selection.auto_scroll_pointer.set(Some(pos));

        if self.selection.auto_scroll_task.is_some() {
            return;
        }

        let pointer_cell = Rc::clone(&self.selection.auto_scroll_pointer);
        let probe_cell = Rc::clone(&self.viewport.frame_probe);

        self.selection.auto_scroll_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;

                let Some(pointer) = pointer_cell.get() else {
                    break;
                };

                let vp = probe_cell.borrow().viewport_bounds;

                let delta = if pointer.y < vp.top() + px(AUTO_SCROLL_EDGE_PX) {
                    -px(AUTO_SCROLL_STEP_PX)
                } else if pointer.y > vp.bottom() - px(AUTO_SCROLL_EDGE_PX) {
                    px(AUTO_SCROLL_STEP_PX)
                } else {
                    break;
                };

                let keep_going = this
                    .update(cx, |this, cx| {
                        if !this.selection.dragging {
                            this.selection.auto_scroll_task = None;
                            return false;
                        }

                        this.list_state.scroll_by(delta);
                        let _ = this.update_drag_focus(pointer, cx);

                        true
                    })
                    .unwrap_or(false);

                if !keep_going {
                    break;
                }
            }
        }));
    }

    pub(super) fn finish_drag(
        &mut self,
        pos: Point<Pixels>,
        primary_modifier: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let origin = self.selection.drag_origin.take();
        let primary_modifier =
            mem::take(&mut self.selection.drag_primary_modifier) || primary_modifier;
        self.selection.clear_drag();

        let drag_distance = origin.map_or(0.0, |start| pointer_distance(pos, start));

        if drag_distance <= DRAG_SELECTION_THRESHOLD_PX {
            let cleared_selection =
                self.selection.range.take().is_some() | self.dismiss_overlays_quiet();

            let link_hit = self.selection.registry.borrow().hit_test_link(pos);
            let mut opened_link_menu = false;

            if let Some((href, anchor_bounds)) = link_hit
                && let Some(target) = classify_markdown_href(href.as_ref())
            {
                if primary_modifier {
                    self.open_detected_target(&target, cx);
                } else {
                    self.open_link_menu(target, anchor_bounds);
                    opened_link_menu = true;
                }
            }

            if opened_link_menu {
                window.focus(&self.focus_handle, cx);
            } else {
                cx.emit(ChatViewEvent::FocusComposer);
            }

            if cleared_selection || opened_link_menu {
                cx.notify();
            }

            return;
        }

        self.update_drag_focus(pos, cx);
        self.finalize_drag_selection(true, window, cx);
    }

    pub(super) fn resolve_selection_meta(
        &self,
        selection: &TranscriptSelection,
    ) -> (bool, Option<DetectedTarget>, bool) {
        if let Some(cached) = self.selection.cached_meta.borrow().as_ref()
            && cached.selection == *selection
            && cached.rows_generation == self.row_cache.rows_generation
        {
            return (
                cached.has_text,
                cached.detected.clone(),
                cached.in_shell_block,
            );
        }

        let rows = self.transcript.grouper.rows();

        let has_text = has_non_whitespace_selection(
            rows,
            selection,
            &self.disclosures.markdown_view_toggles,
            &self.disclosures.animated,
        );

        let detected = has_text
            .then(|| {
                extract_selected_text_prefix(
                    rows,
                    selection,
                    &self.disclosures.markdown_view_toggles,
                    &self.disclosures.animated,
                    MAX_SELECTION_TARGET_SCAN_CHARS,
                )
                .and_then(|prefix| detect_target_from_selection(&prefix))
            })
            .flatten();

        let in_shell_block = has_text
            && self
                .selection
                .registry
                .borrow()
                .selection_in_shell_code_block(selection);

        *self.selection.cached_meta.borrow_mut() = Some(CachedSelectionMeta {
            selection: selection.clone(),
            rows_generation: self.row_cache.rows_generation,
            has_text,
            detected: detected.clone(),
            in_shell_block,
        });

        (has_text, detected, in_shell_block)
    }

    pub(super) fn build_selection_menu_payload(
        &self,
        detected: Option<DetectedTarget>,
        in_shell_block: bool,
        cx: &Context<Self>,
    ) -> (Option<DetectedTarget>, SelectionMenuCallbacks) {
        let entity = cx.entity();

        let (on_open_file, on_add_reference, on_open_url) = match &detected {
            Some(DetectedTarget::LocalFile { file_path, .. }) => {
                let entity_ref = entity.clone();
                let ref_path = file_path.clone();

                let add_ref: SelectionMenuAction = Rc::new(move |_window, cx| {
                    let path = ref_path.clone();
                    entity_ref.update(cx, |this, cx| {
                        this.clear_selection(cx);
                        cx.emit(ChatViewEvent::AddFileReference(path));
                    });
                });

                (
                    Some(menu_dismiss_emit(
                        &entity,
                        file_path.clone(),
                        ChatViewEvent::OpenFile,
                    )),
                    Some(add_ref),
                    None,
                )
            }
            Some(DetectedTarget::ExternalUrl { url, .. }) => (
                None,
                None,
                Some(menu_dismiss_emit(
                    &entity,
                    url.clone(),
                    ChatViewEvent::OpenUrl,
                )),
            ),
            None => (None, None, None),
        };

        let callbacks = SelectionMenuCallbacks {
            on_copy: selection_extract_action(&entity, false, ChatViewEvent::CopyText),
            on_quote: selection_extract_action(&entity, true, ChatViewEvent::QuoteSelection),
            on_ask_in_side: self
                .side_chat_action_enabled
                .then(|| selection_extract_action(&entity, true, ChatViewEvent::AskInSideChat)),
            on_send_to_terminal: in_shell_block
                .then(|| selection_extract_action(&entity, true, ChatViewEvent::SendToTerminal)),
            on_open_file,
            on_add_reference,
            on_open_url,
        };

        (detected, callbacks)
    }

    pub(super) fn open_detected_target(&self, target: &DetectedTarget, cx: &mut Context<Self>) {
        match target {
            DetectedTarget::LocalFile { file_path, .. } => {
                cx.emit(ChatViewEvent::OpenFile(file_path.clone()));
            }
            DetectedTarget::ExternalUrl { url, .. } => {
                cx.emit(ChatViewEvent::OpenUrl(url.clone()));
            }
        }
    }

    pub(super) fn handle_key_down(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();

        if key == "escape" {
            if let Some(menu) = self.selection.popup_menu.take() {
                cx.stop_propagation();
                if !matches!(menu, TranscriptPopupMenu::SelectionContext(_)) {
                    cx.emit(ChatViewEvent::FocusComposer);
                }
                cx.notify();
                return;
            }

            if self.selection.range.is_some() || self.selection.menu_open {
                cx.stop_propagation();
                self.clear_selection(cx);
                cx.emit(ChatViewEvent::FocusComposer);
                return;
            }
        }

        let copy_mod = is_primary_modifier(event.keystroke.modifiers, cx.platform_info().os);

        if copy_mod
            && key.eq_ignore_ascii_case("c")
            && !event.keystroke.modifiers.alt
            && !event.keystroke.modifiers.shift
            && self.has_non_whitespace_selection()
        {
            cx.stop_propagation();

            self.extract_selected_text_for_action(cx, |text, this, cx| {
                this.selection.menu_open = false;
                this.selection.clear_selection_context_menu();
                cx.emit(ChatViewEvent::CopyText(text));
                cx.notify();
            });
        }
    }

    pub(super) fn reconcile_selection_after_rows_changed(&mut self) {
        if let Some(selection) = self.selection.range.as_mut()
            && !selection.reconcile_row_indices_from_map(&self.row_cache.row_index_by_key)
        {
            self.selection.clear_range_and_context();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui::{AppContext as _, SharedString, TestAppContext, WindowAppearance};
    use nmd_base::id::{ChatId, TranscriptItemId};
    use nmd_i18n::{ResolvedLocale, UiLocale};
    use nmd_protocol::chat::{
        ChatPhase, ChatSnapshot, TranscriptItem, UserMessageItem, ViewCursor, ViewSlots,
    };
    use nmd_protocol::state::ChatWidthPreference;

    use super::ChatView;
    use crate::selection::{
        ASYNC_SELECTION_EXTRACT_ROW_THRESHOLD, SelectionPoint, TranscriptSelection,
    };

    fn snapshot_with_user_messages(count: usize) -> ChatSnapshot {
        let items = (0..count)
            .map(|idx| {
                TranscriptItem::UserMessage(Box::new(UserMessageItem {
                    id: TranscriptItemId::from(format!("u-{idx}")),
                    turn: idx as u32 + 1,
                    text: format!("Message line {idx}"),
                    text_bytes: None,
                    text_omitted: false,
                    attachments: Vec::new(),
                    references: None,
                    async_question_replies: None,
                    created_at_ms: 1000 + idx as u64,
                }))
            })
            .collect();

        ChatSnapshot {
            chat_id: ChatId::from("chat-selection-test"),
            cursor: ViewCursor {
                revision: 1,
                start_index: 0,
                end_index: count,
                total_items: count,
            },
            items,
            slots: ViewSlots {
                phase: ChatPhase::Idle,
                ..Default::default()
            },
        }
    }

    #[gpui::test]
    async fn large_selection_extracts_asynchronously_and_drops_stale_results(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            nmd_ui::init(cx, WindowAppearance::Light);
            UiLocale::set(cx, ResolvedLocale::En);
        });
        let row_count = ASYNC_SELECTION_EXTRACT_ROW_THRESHOLD + 16;
        let snapshot = snapshot_with_user_messages(row_count);

        let view = cx.new(|cx| {
            let mut view = ChatView::new(
                ChatId::from("chat-selection-test"),
                "Test",
                ChatWidthPreference::Comfortable,
                cx,
            );
            view.apply_snapshot(snapshot, cx);

            view
        });

        let full_selection = view.read_with(cx, |view, _| {
            let rows = view.transcript.grouper.rows();
            let last_idx = rows.len() - 1;

            TranscriptSelection {
                anchor: SelectionPoint {
                    row_key: rows[0].key().clone(),
                    row_index: 0,
                    segment_index: 0,
                    byte_offset: 0,
                },
                focus: SelectionPoint {
                    row_key: rows[last_idx].key().clone(),
                    row_index: last_idx,
                    segment_index: 0,
                    byte_offset: format!("Message line {}", row_count - 1).len(),
                },
            }
        });

        let expected = view.update(cx, |view, _| {
            view.selection.range = Some(full_selection.clone());
            assert!(view.selection_needs_async_extract());
            assert!(view.has_non_whitespace_selection());
            view.selected_text()
        });

        // 1. Background extraction completes after executor settles, not synchronously.
        let delivered = Rc::new(RefCell::new(None::<SharedString>));
        let delivered_sink = delivered.clone();

        let scheduled = view.update(cx, |view, cx| {
            view.extract_selected_text_for_action(cx, move |text, _view, _cx| {
                *delivered_sink.borrow_mut() = Some(text);
            })
        });
        assert!(scheduled);
        assert!(
            delivered.borrow().is_none(),
            "selections spanning more than 64 rows must not extract synchronously"
        );

        cx.run_until_parked();
        assert_eq!(
            delivered.borrow().as_ref().map(SharedString::as_ref),
            Some(expected.as_str())
        );

        // 2. Clearing selection before background extraction finishes discards stale results.
        let stale_called = Rc::new(RefCell::new(false));
        let stale_flag = stale_called.clone();

        view.update(cx, |view, cx| {
            let started = view.extract_selected_text_for_action(cx, move |_text, _view, _cx| {
                *stale_flag.borrow_mut() = true;
            });
            assert!(started);
            view.clear_selection(cx);
        });

        cx.run_until_parked();
        assert!(
            !*stale_called.borrow(),
            "stale async extraction must be discarded after selection clears"
        );
    }
}
