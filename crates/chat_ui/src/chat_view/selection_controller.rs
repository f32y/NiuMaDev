//! Mouse/keyboard text selection, drag auto-scroll, link menus, and smart path resolution.

use std::mem;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    App, Bounds, Context, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Pixels, Point, SharedString, Window, px,
};
use nmd_base::path::{is_local_absolute_path, normalize_local_path, relative_path_within_root};
use nmd_ui::is_primary_modifier;

use super::{
    AUTO_SCROLL_EDGE_PX, AUTO_SCROLL_STEP_PX, CachedSelectionSnapshot, ChatView, ChatViewEvent,
    DRAG_SELECTION_THRESHOLD_PX,
};
use crate::selection::{
    DetectedTarget, TranscriptSelection, classify_markdown_href, detect_target_from_selection,
    extract_selected_text,
};
use crate::selection_menu::{LinkMenuState, SelectionMenuCallbacks};

impl ChatView {
    pub fn selected_text(&self) -> String {
        let Some(selection) = &self.selection else {
            return String::new();
        };

        extract_selected_text(
            self.grouper.rows(),
            selection,
            &self.expanded_code_blocks,
            &self.expanded_work_groups,
            &self.semantic_groups,
            &self.expanded_tool_steps,
        )
    }

    pub fn segment_bounds(&self, row_index: usize, segment_index: u32) -> Option<Bounds<Pixels>> {
        self.selection_registry
            .borrow()
            .segments()
            .iter()
            .find(|seg| seg.row_index == row_index && seg.id.segment_index == segment_index)
            .map(|seg| seg.bounds)
    }

    pub fn link_bounds(&self, href_substr: &str) -> Option<Bounds<Pixels>> {
        let registry = self.selection_registry.borrow();

        for seg in registry.segments() {
            for (range, href) in &seg.links {
                if href.contains(href_substr) {
                    let rects = seg
                        .layout
                        .compute_range_rects(seg.text.as_ref(), range.clone());

                    if let Some(first) = rects.first().copied() {
                        return Some(first);
                    }
                }
            }
        }

        None
    }

    pub fn clear_selection(&mut self, cx: &mut Context<Self>) {
        let changed = self.selection.take().is_some()
            || self.selection_menu_open
            || self.selection_context_menu.take().is_some()
            || self.link_menu.take().is_some()
            || self.dragging_selection;

        self.dragging_selection = false;
        self.drag_origin = None;
        self.drag_primary_modifier = false;
        self.selection_menu_open = false;
        *self.cached_selection_snapshot.borrow_mut() = None;

        self.auto_scroll_pointer.set(None);

        self.auto_scroll_task = None;

        if changed {
            cx.notify();
        }
    }

    /// Cancels an in-progress pointer drag if a child row action fired without stopping
    /// `MouseDown` propagation, preventing a subsequent `MouseUp` or `MouseMove` from
    /// turning the click into a phantom text selection.
    pub(super) fn cancel_pending_drag(&mut self, cx: &mut Context<Self>) {
        if !self.dragging_selection && self.drag_origin.is_none() {
            return;
        }

        self.dragging_selection = false;
        self.drag_origin = None;
        self.drag_primary_modifier = false;

        self.auto_scroll_pointer.set(None);

        self.auto_scroll_task = None;

        if self
            .selection
            .as_ref()
            .is_some_and(TranscriptSelection::is_collapsed)
        {
            self.selection = None;
            self.selection_menu_open = false;
            self.selection_context_menu = None;
            *self.cached_selection_snapshot.borrow_mut() = None;

            cx.notify();
        }
    }

    pub fn dismiss_floating_menus(&mut self, cx: &mut Context<Self>) {
        let changed = self.selection_menu_open
            || self.selection_context_menu.take().is_some()
            || self.link_menu.take().is_some();

        self.selection_menu_open = false;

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

    pub(super) fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let had_overlay = self.link_menu.take().is_some()
            || self.selection_context_menu.take().is_some()
            || self.selection_menu_open;

        self.selection_menu_open = false;

        self.auto_scroll_pointer.set(None);

        self.auto_scroll_task = None;

        if event.click_count >= 2 {
            self.dragging_selection = false;
            self.drag_origin = None;
            self.drag_primary_modifier = false;

            let expanded = self
                .selection_registry
                .borrow()
                .expand_click_selection(event.position, event.click_count);

            if let Some(sel) = expanded {
                self.selection = Some(sel);
                self.selection_menu_open = !self.selected_text().trim().is_empty();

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
            .selection_registry
            .borrow()
            .hit_test_point(event.position);

        let had_selection = self.selection.take().is_some();

        self.drag_origin = Some(event.position);
        self.drag_primary_modifier = is_primary_modifier(event.modifiers, cx.platform_info().os);

        if let Some(pt) = hit {
            self.selection = Some(TranscriptSelection {
                anchor: pt.clone(),
                focus: pt,
            });

            self.dragging_selection = true;
        } else {
            self.dragging_selection = false;
        }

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
        self.dragging_selection = false;
        self.drag_origin = None;
        self.drag_primary_modifier = false;

        self.auto_scroll_pointer.set(None);

        self.auto_scroll_task = None;

        let link_hit = self
            .selection_registry
            .borrow()
            .hit_test_link(event.position);

        if let Some((href, anchor_bounds)) = link_hit
            && let Some(target) = classify_markdown_href(href.as_ref())
        {
            cx.stop_propagation();

            window.focus(&self.focus_handle, cx);

            self.selection_menu_open = false;
            self.selection_context_menu = None;

            self.open_link_menu(target, anchor_bounds);

            cx.notify();

            return;
        }

        let had_link_menu = self.link_menu.take().is_some();

        let in_active_selection = self.selection.as_ref().is_some_and(|sel| {
            !sel.is_collapsed()
                && self
                    .selection_registry
                    .borrow()
                    .selection_anchor_bounds(sel)
                    .is_some_and(|bounds| bounds.contains(&event.position))
        });

        if in_active_selection && !self.selected_text().trim().is_empty() {
            cx.stop_propagation();

            window.focus(&self.focus_handle, cx);

            self.selection_menu_open = false;
            self.selection_context_menu_epoch = self.selection_context_menu_epoch.wrapping_add(1);
            self.selection_context_menu = Some(event.position);

            cx.notify();

            return;
        }

        let had_context_menu = self.selection_context_menu.take().is_some();
        let had_selection_menu = self.selection_menu_open;

        self.selection_menu_open = false;

        // Avoid `.track_focus` stealing focus on a non-selection/non-link right-click.
        window.prevent_default();

        if had_link_menu || had_context_menu || had_selection_menu {
            cx.notify();
        }
    }

    pub(super) fn dismiss_selection_context_menu_if_epoch(
        &mut self,
        epoch: u64,
        cx: &mut Context<Self>,
    ) {
        if self.selection_context_menu_epoch == epoch
            && self.selection_context_menu.take().is_some()
        {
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

        self.link_menu_epoch = self.link_menu_epoch.wrapping_add(1);

        self.link_menu = Some(LinkMenuState {
            target,
            relative_path,
            anchor_bounds,
        });
    }

    pub(super) fn dismiss_link_menu_if_epoch(&mut self, epoch: u64, cx: &mut Context<Self>) {
        if self.link_menu_epoch == epoch && self.link_menu.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.dragging_selection {
            return;
        }

        if event.pressed_button != Some(MouseButton::Left) {
            self.finish_drag_on_released_move(window, cx);

            return;
        }

        let moved_enough = self.drag_origin.is_some_and(|origin| {
            let dx = f32::from(event.position.x - origin.x);
            let dy = f32::from(event.position.y - origin.y);

            dx.hypot(dy) > DRAG_SELECTION_THRESHOLD_PX
        });

        if !moved_enough {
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
        if !self.dragging_selection && self.drag_origin.is_none() {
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
        if !self.dragging_selection && self.drag_origin.is_none() {
            return;
        }

        let origin = self.drag_origin.take();

        let primary_modifier = mem::take(&mut self.drag_primary_modifier)
            || is_primary_modifier(event.modifiers, cx.platform_info().os);

        let was_dragging = mem::take(&mut self.dragging_selection);

        self.auto_scroll_pointer.set(None);

        self.auto_scroll_task = None;

        if was_dragging {
            let drag_distance = origin.map_or(0.0, |start| {
                let dx = f32::from(event.position.x - start.x);
                let dy = f32::from(event.position.y - start.y);

                dx.hypot(dy)
            });

            if drag_distance > DRAG_SELECTION_THRESHOLD_PX {
                self.drag_origin = origin;
                self.drag_primary_modifier = primary_modifier;
                self.dragging_selection = true;

                self.finish_drag(event.position, primary_modifier, window, cx);

                return;
            }
        }

        let cleared_selection = self.selection.take().is_some()
            || self.selection_menu_open
            || self.selection_context_menu.take().is_some();

        self.selection_menu_open = false;

        if cleared_selection {
            cx.notify();
        }
    }

    /// Finalizes a drag when `MouseMove` reveals the left button is already released (for
    /// example, if `MouseUp` was consumed outside the window). Unlike `finish_drag`, this
    /// never moves `selection.focus` to the unpressed cursor position.
    fn finish_drag_on_released_move(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dragging_selection = false;
        self.drag_origin = None;
        self.drag_primary_modifier = false;

        self.auto_scroll_pointer.set(None);

        self.auto_scroll_task = None;

        let has_selection = self
            .selection
            .as_ref()
            .is_some_and(|sel| !sel.is_collapsed())
            && !self.selected_text().trim().is_empty();

        if has_selection {
            self.selection_menu_open = true;
            self.selection_context_menu = None;

            window.focus(&self.focus_handle, cx);

            cx.notify();
        } else {
            let changed = self.selection.take().is_some()
                || self.selection_menu_open
                || self.selection_context_menu.take().is_some();

            self.selection_menu_open = false;

            if changed {
                *self.cached_selection_snapshot.borrow_mut() = None;

                cx.notify();
            }
        }
    }

    pub(super) fn update_drag_focus(&mut self, pos: Point<Pixels>, cx: &mut Context<Self>) -> bool {
        let Some(next_focus) = self.selection_registry.borrow().hit_test_point(pos) else {
            return false;
        };

        if let Some(selection) = self.selection.as_mut()
            && selection.focus != next_focus
        {
            selection.focus = next_focus;
            self.selection_menu_open = false;
            self.selection_context_menu = None;

            cx.notify();

            return true;
        }

        false
    }

    pub(super) fn sync_drag_auto_scroll(&mut self, pos: Point<Pixels>, cx: &mut Context<Self>) {
        let bounds = self.frame_probe.borrow().viewport_bounds;

        if bounds.size.height <= px(0.0) {
            return;
        }

        let top_edge = bounds.top() + px(AUTO_SCROLL_EDGE_PX);
        let bottom_edge = bounds.bottom() - px(AUTO_SCROLL_EDGE_PX);
        let near_edge = pos.y < top_edge || pos.y > bottom_edge;

        if !near_edge {
            self.auto_scroll_pointer.set(None);

            self.auto_scroll_task = None;

            return;
        }

        self.auto_scroll_pointer.set(Some(pos));

        if self.auto_scroll_task.is_some() {
            return;
        }

        let pointer_cell = Rc::clone(&self.auto_scroll_pointer);
        let probe_cell = Rc::clone(&self.frame_probe);

        self.auto_scroll_task = Some(cx.spawn(async move |this, cx| {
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
                        if !this.dragging_selection {
                            this.auto_scroll_task = None;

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
        let origin = self.drag_origin.take();
        let primary_modifier = mem::take(&mut self.drag_primary_modifier) || primary_modifier;

        self.dragging_selection = false;

        self.auto_scroll_pointer.set(None);

        self.auto_scroll_task = None;

        let drag_distance = origin.map_or(0.0, |start| {
            let dx = f32::from(pos.x - start.x);
            let dy = f32::from(pos.y - start.y);

            dx.hypot(dy)
        });

        if drag_distance <= DRAG_SELECTION_THRESHOLD_PX {
            let cleared_selection = self.selection.take().is_some()
                || self.selection_menu_open
                || self.selection_context_menu.take().is_some();

            self.selection_menu_open = false;

            let link_hit = self.selection_registry.borrow().hit_test_link(pos);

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

        let text = self.selected_text();

        if self
            .selection
            .as_ref()
            .is_some_and(|sel| !sel.is_collapsed())
            && !text.trim().is_empty()
        {
            self.selection_menu_open = true;
            self.selection_context_menu = None;

            window.focus(&self.focus_handle, cx);
        } else {
            self.selection = None;
            self.selection_menu_open = false;
            self.selection_context_menu = None;

            cx.emit(ChatViewEvent::FocusComposer);
        }

        cx.notify();
    }

    pub(super) fn resolve_selection_snapshot(
        &self,
        selection: &TranscriptSelection,
    ) -> (SharedString, Option<DetectedTarget>, bool) {
        if let Some(cached) = self.cached_selection_snapshot.borrow().as_ref()
            && cached.selection == *selection
            && cached.rows_generation == self.rows_generation
        {
            return (
                cached.selected_text.clone(),
                cached.detected.clone(),
                cached.in_shell_block,
            );
        }

        let raw_text = self.selected_text();
        let detected = detect_target_from_selection(&raw_text);

        let in_shell_block = self
            .selection_registry
            .borrow()
            .selection_in_shell_code_block(selection);

        let selected_text = SharedString::from(raw_text);

        *self.cached_selection_snapshot.borrow_mut() = Some(CachedSelectionSnapshot {
            selection: selection.clone(),
            rows_generation: self.rows_generation,
            selected_text: selected_text.clone(),
            detected: detected.clone(),
            in_shell_block,
        });

        (selected_text, detected, in_shell_block)
    }

    pub(super) fn build_selection_menu_payload(
        &self,
        selected_text: SharedString,
        detected: Option<DetectedTarget>,
        in_shell_block: bool,
        cx: &Context<Self>,
    ) -> (Option<DetectedTarget>, SelectionMenuCallbacks) {
        let copy_text = selected_text.clone();
        let quote_text = selected_text.clone();
        let side_text = selected_text.clone();
        let terminal_text = selected_text;

        let entity_copy = cx.entity().clone();
        let entity_quote = cx.entity().clone();

        let on_ask_in_side = self.side_chat_action_enabled.then(|| {
            let entity_side = cx.entity().clone();
            let text = side_text;

            Rc::new(move |_window: &mut Window, cx: &mut App| {
                let text = text.clone();

                entity_side.update(cx, |this, cx| {
                    this.clear_selection(cx);

                    cx.emit(ChatViewEvent::AskInSideChat(text));
                });
            }) as Rc<dyn Fn(&mut Window, &mut App)>
        });

        let on_send_to_terminal = in_shell_block.then(|| {
            let entity_term = cx.entity().clone();
            let text = terminal_text;

            Rc::new(move |_window: &mut Window, cx: &mut App| {
                let text = text.clone();

                entity_term.update(cx, |this, cx| {
                    this.clear_selection(cx);

                    cx.emit(ChatViewEvent::SendToTerminal(text));
                });
            }) as Rc<dyn Fn(&mut Window, &mut App)>
        });

        let on_open_file = match &detected {
            Some(DetectedTarget::LocalFile { file_path, .. }) => {
                let entity_open = cx.entity().clone();
                let path = file_path.clone();

                Some(Rc::new(move |_window: &mut Window, cx: &mut App| {
                    let path = path.clone();

                    entity_open.update(cx, |this, cx| {
                        this.dismiss_floating_menus(cx);

                        cx.emit(ChatViewEvent::OpenFile(path));
                    });
                }) as Rc<dyn Fn(&mut Window, &mut App)>)
            }
            _ => None,
        };

        let on_add_reference = match &detected {
            Some(DetectedTarget::LocalFile { file_path, .. }) => {
                let entity_ref = cx.entity().clone();
                let path = file_path.clone();

                Some(Rc::new(move |_window: &mut Window, cx: &mut App| {
                    let path = path.clone();

                    entity_ref.update(cx, |this, cx| {
                        this.clear_selection(cx);

                        cx.emit(ChatViewEvent::AddFileReference(path));
                    });
                }) as Rc<dyn Fn(&mut Window, &mut App)>)
            }
            _ => None,
        };

        let on_open_url = match &detected {
            Some(DetectedTarget::ExternalUrl { url, .. }) => {
                let entity_url = cx.entity().clone();
                let url = url.clone();

                Some(Rc::new(move |_window: &mut Window, cx: &mut App| {
                    let url = url.clone();

                    entity_url.update(cx, |this, cx| {
                        this.dismiss_floating_menus(cx);

                        cx.emit(ChatViewEvent::OpenUrl(url));
                    });
                }) as Rc<dyn Fn(&mut Window, &mut App)>)
            }
            _ => None,
        };

        let callbacks = SelectionMenuCallbacks {
            on_copy: Rc::new(move |_window, cx| {
                let text = copy_text.clone();

                entity_copy.update(cx, |this, cx| {
                    this.dismiss_floating_menus(cx);

                    cx.emit(ChatViewEvent::CopyText(text));
                });
            }),
            on_quote: Rc::new(move |_window, cx| {
                let text = quote_text.clone();

                entity_quote.update(cx, |this, cx| {
                    this.clear_selection(cx);

                    cx.emit(ChatViewEvent::QuoteSelection(text));
                });
            }),
            on_ask_in_side,
            on_send_to_terminal,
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
            if self.selection_context_menu.take().is_some() {
                cx.stop_propagation();

                cx.notify();

                return;
            }

            if self.link_menu.take().is_some() {
                cx.stop_propagation();

                cx.emit(ChatViewEvent::FocusComposer);
                cx.notify();

                return;
            }

            if self.selection.is_some() || self.selection_menu_open {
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
            && self
                .selection
                .as_ref()
                .is_some_and(|sel| !sel.is_collapsed())
        {
            let text = self.selected_text();

            if !text.is_empty() {
                cx.stop_propagation();

                self.selection_menu_open = false;
                self.selection_context_menu = None;

                cx.emit(ChatViewEvent::CopyText(SharedString::from(text)));
                cx.notify();
            }
        }
    }

    pub(super) fn reconcile_selection_after_rows_changed(&mut self) {
        if let Some(selection) = self.selection.as_mut()
            && !selection.reconcile_row_indices_from_map(&self.cached_row_index_by_key)
        {
            self.selection = None;
            self.selection_menu_open = false;
            self.selection_context_menu = None;
            *self.cached_selection_snapshot.borrow_mut() = None;
        }
    }
}
