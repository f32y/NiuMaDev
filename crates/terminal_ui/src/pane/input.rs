use std::ops::Range;

use gpui::{
    App, Bounds, Context, EntityInputHandler, ExternalPaths, KeyDownEvent, KeyUpEvent, Modifiers,
    MouseButton as GpuiMouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, OperatingSystem,
    Pixels, Point, ScrollDelta, ScrollEvent, UTF16Selection, Window, px,
};
use nmd_terminal::{
    AutoScrollDir, KeyAction, KeyGuardDecision, KeyInput, MouseAction, MouseButton,
    MouseEventInput, OptionAsAlt, PaneController, PublishedFrame, SelectionMode, TargetPlatform,
    TerminalKey, TerminalModes, TerminalModifiers, WheelOutcome, escape_path_for_shell,
};

use crate::pane::selection::SelectionExpandOp;
use crate::pane::{TerminalContextMenuState, TerminalPane};
use crate::viewport::ViewportMode;

impl TerminalPane {
    pub fn paste_from_clipboard(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        if text.is_empty() {
            return;
        }

        let changed = self.prepare_for_input();
        self.session.paste_text(text, true, true);

        if changed {
            cx.notify();
        }
    }

    pub(super) fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.context_menu.is_some() {
            if event.keystroke.key.eq_ignore_ascii_case("escape") {
                self.context_menu = None;
                cx.stop_propagation();
                cx.notify();
            }

            return;
        }

        let key = TerminalKey::from_key_name(&event.keystroke.key);
        let mods = gpui_modifiers_to_terminal(event.keystroke.modifiers);
        let os = cx.platform_info().os;

        let platform = match os {
            OperatingSystem::Windows => TargetPlatform::Windows,
            OperatingSystem::Mac => TargetPlatform::MacOs,
            _ => TargetPlatform::Linux,
        };

        match self
            .controller
            .classify_key_down(key, mods, event.prefer_character_input, platform)
        {
            KeyGuardDecision::IgnoreForCharacterInput | KeyGuardDecision::PassThroughToSystem => {
                return;
            }
            KeyGuardDecision::SmartCopyAndClearSelection => {
                self.copy_selection_or_screen(cx);
                self.controller.clear_selection();
                cx.stop_propagation();
                cx.notify();
                return;
            }
            KeyGuardDecision::EncodeToPty => {}
        }

        // Do not hijack macOS Cmd shortcuts unless the action system left them unhandled;
        // pure Cmd+key sequences without an action should not send stray chars to the shell.
        if os == OperatingSystem::Mac
            && event.keystroke.modifiers.platform
            && !event.keystroke.modifiers.control
        {
            return;
        }

        let text = event.keystroke.key_char.clone();
        let unshifted = unshifted_codepoint(&event.keystroke.key);

        if key == TerminalKey::Unidentified && text.as_deref().is_none_or(str::is_empty) {
            return;
        }

        let action = if event.is_held {
            KeyAction::Repeat
        } else {
            KeyAction::Press
        };

        let consumed_modifiers = if text.is_some() && mods.contains(TerminalModifiers::SHIFT) {
            TerminalModifiers::SHIFT
        } else {
            TerminalModifiers::empty()
        };

        let key_input = KeyInput {
            key,
            action,
            modifiers: mods,
            consumed_modifiers,
            text,
            unshifted_codepoint: unshifted,
            composing: false,
        };

        let had_selection = self.controller.selection.is_some();
        self.controller.record_key_press(key);
        self.controller.clear_selection();
        self.scroll_to_bottom();
        self.session.send_key(key_input, self.option_as_alt(cx));

        // Stop propagation immediately so Windows does not also synthesize a duplicate WM_CHAR.
        cx.stop_propagation();

        // Only force an immediate redraw when local selection state cleared; PTY echo wakes
        // the pane once output arrives, avoiding an extra redundant frame per keystroke.
        if had_selection {
            cx.notify();
        }
    }

    pub(super) fn handle_key_up(
        &mut self,
        event: &KeyUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = TerminalKey::from_key_name(&event.keystroke.key);

        if !self.controller.take_key_release(key)
            || !self
                .session
                .modes()
                .contains(TerminalModes::REPORT_EVENT_TYPES)
        {
            return;
        }

        let key_input = KeyInput {
            key,
            action: KeyAction::Release,
            modifiers: gpui_modifiers_to_terminal(event.keystroke.modifiers),
            consumed_modifiers: TerminalModifiers::empty(),
            text: None,
            unshifted_codepoint: unshifted_codepoint(&event.keystroke.key),
            composing: false,
        };
        self.session.send_key(key_input, self.option_as_alt(cx));
    }

    pub(super) fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        let dismissed_menu = self.context_menu.take().is_some();

        if dismissed_menu {
            cx.notify();
        }

        self.pending_block_click = None;
        let frame = self.session.latest_frame();

        match event.button {
            GpuiMouseButton::Right => {
                if self.try_report_mouse(
                    MouseAction::Press,
                    Some(MouseButton::Right),
                    event.position,
                    event.modifiers,
                    &frame,
                ) {
                    return;
                }

                let hovered_block = self.hovered_block_at(event.position);

                let block_has_command = hovered_block.is_some_and(|id| {
                    self.session
                        .block_snapshot()
                        .find_by_id(id)
                        .is_some_and(|e| e.meta.command.is_some())
                });

                self.context_menu_counter = self.context_menu_counter.wrapping_add(1);

                self.context_menu = Some(TerminalContextMenuState {
                    position: event.position,
                    block_id: hovered_block,
                    block_has_command,
                    transition_key: self.context_menu_counter,
                });

                cx.notify();

                return;
            }
            GpuiMouseButton::Middle => {
                let _ = self.try_report_mouse(
                    MouseAction::Press,
                    Some(MouseButton::Middle),
                    event.position,
                    event.modifiers,
                    &frame,
                );

                return;
            }
            GpuiMouseButton::Left => {}
            _ => return,
        }

        // Cmd/Ctrl + Click opens hovered link (resolving uncached file paths / frozen blocks off-thread).
        if nmd_ui::is_primary_modifier(event.modifiers, cx.platform_info().os)
            && self.open_link_at_click(event.position, &frame, cx)
        {
            return;
        }
        if self.try_report_mouse(
            MouseAction::Press,
            Some(MouseButton::Left),
            event.position,
            event.modifiers,
            &frame,
        ) {
            return;
        }

        if !dismissed_menu && event.click_count == 1 && !event.modifiers.alt {
            self.pending_block_click = Some(self.hovered_block_at(event.position));
        }

        let hit = self
            .render_state
            .borrow()
            .hit_map
            .hit_test(event.position, true);

        if let Some(hit) = hit {
            let prev_selection = self.controller.selection;

            if event.click_count <= 1 {
                self.selection_expand_seq = self.selection_expand_seq.wrapping_add(1);
                self.controller
                    .start_simple_selection(hit.point, event.modifiers.alt);
            } else {
                let mode = if event.click_count >= 3 {
                    SelectionMode::Line
                } else {
                    SelectionMode::Word
                };

                self.expand_selection_at(
                    &frame,
                    hit.point,
                    mode,
                    SelectionExpandOp::Start {
                        click_count: event.click_count,
                        alt_held: event.modifiers.alt,
                    },
                    cx,
                );
            }

            if self.controller.selection != prev_selection {
                cx.notify();
            }
        }
    }

    pub(super) fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let frame = self.session.latest_frame();

        if self.controller.drag.active {
            let prev_selection = self.controller.selection;
            let mut scrolled = false;

            let hit = self
                .render_state
                .borrow()
                .hit_map
                .hit_test(event.position, true);

            if let Some(hit) = hit
                && self.controller.drag.last_point != Some(hit.point)
            {
                if matches!(
                    self.controller.drag.mode,
                    SelectionMode::Char | SelectionMode::Block
                ) {
                    self.controller.update_simple_selection_drag(hit.point);
                } else {
                    let mode = self.controller.drag.mode;
                    self.expand_selection_at(&frame, hit.point, mode, SelectionExpandOp::Drag, cx);
                }
            }

            // Edge auto-scroll while dragging outside the viewport bounds.
            let auto_scroll_ctx = {
                let state = self.render_state.borrow();
                state
                    .hit_map
                    .pane_bounds
                    .map(|bounds| (bounds, state.hit_map.mode, state.last_cell.height_px))
            };

            if let Some((bounds, mode, cell_height_px)) = auto_scroll_ctx {
                let signed_lines = match self.controller.drag_auto_scroll(
                    f32::from(event.position.y),
                    f32::from(bounds.top()),
                    f32::from(bounds.bottom()),
                ) {
                    AutoScrollDir::Up(lines) => Some(-lines),
                    AutoScrollDir::Down(lines) => Some(lines),
                    AutoScrollDir::None => None,
                };

                if let Some(delta) = signed_lines {
                    if mode == ViewportMode::BlockList {
                        self.list_state.scroll_by(px(delta * cell_height_px));
                    } else {
                        self.session.scroll_delta(-(delta.round() as isize));
                    }

                    scrolled = true;
                }
            }

            if self.controller.selection != prev_selection || scrolled {
                cx.notify();
            }

            return;
        }

        let button = event.pressed_button.and_then(gpui_button_to_terminal);

        if button.is_some() || frame.modes.contains(TerminalModes::MOUSE_MOTION) {
            let _ = self.try_report_mouse(
                MouseAction::Motion,
                button,
                event.position,
                event.modifiers,
                &frame,
            );
        }

        if self.update_hovered_link(event.position, event.modifiers, &frame, cx) {
            cx.notify();
        }
    }

    pub(super) fn handle_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let frame = self.session.latest_frame();

        if let Some(button) = gpui_button_to_terminal(event.button) {
            let _ = self.try_report_mouse(
                MouseAction::Release,
                Some(button),
                event.position,
                event.modifiers,
                &frame,
            );
        }

        let mut should_notify = false;

        if self.controller.drag.active {
            self.controller.finish_selection_drag();
            if self.controller.active_block_id.is_some() {
                should_notify = true;
            }
        }

        if event.button == GpuiMouseButton::Left
            && let Some(down_block) = self.pending_block_click.take()
            && self.controller.selection.is_none()
        {
            let up_block = self.hovered_block_at(event.position);
            if up_block == down_block && self.controller.toggle_active_block(up_block) {
                should_notify = true;
            }
        }

        if should_notify {
            cx.notify();
        }
    }

    pub(crate) fn handle_scroll_wheel(
        &mut self,
        event: &ScrollEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let frame = self.session.latest_frame();

        let (mode, cell) = {
            let state = self.render_state.borrow();
            (state.hit_map.mode, state.last_cell)
        };

        // In BlockList mode without mouse reporting, GPUI's `List` handles smooth scrolling directly.
        if mode == ViewportMode::BlockList
            && !PaneController::should_report_mouse(frame.modes, event.modifiers.shift)
        {
            return;
        }

        let delta_lines = match event.delta {
            ScrollDelta::Lines(delta) => delta.y * 3.0,
            ScrollDelta::Pixels(delta) => f32::from(delta.y) / cell.height_px.max(1.0),
        };

        let (col, row) = self
            .render_state
            .borrow()
            .hit_map
            .hit_test_live_cell(event.position, frame.cols, frame.rows)
            .unwrap_or((0, 0));

        let outcome = self.controller.route_wheel(
            delta_lines,
            &frame,
            col,
            row,
            cell.width_px.round().max(1.0) as u16,
            cell.height_px.round().max(1.0) as u16,
            gpui_modifiers_to_terminal(event.modifiers),
            event.modifiers.shift,
        );

        match outcome {
            WheelOutcome::None => {}
            WheelOutcome::MouseReport(events) => {
                for ev in events {
                    self.session.send_mouse(ev);
                }
                cx.stop_propagation();
            }
            WheelOutcome::AltScreenArrows(bytes) => {
                self.session.send_input(bytes);
                cx.stop_propagation();
            }
            WheelOutcome::ScrollLines(lines) => {
                self.session.scroll_delta(lines);
                cx.stop_propagation();
            }
        }
    }

    pub(super) fn handle_drop_paths(
        &mut self,
        paths: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let shell = self.session.shell();

        let escaped: Vec<String> = paths
            .paths()
            .iter()
            .map(|path| escape_path_for_shell(path, shell))
            .collect();

        if escaped.is_empty() {
            return;
        }

        let scrolled = self.scroll_to_bottom_if_needed();
        window.focus(&self.focus_handle, cx);
        self.session.paste_text(escaped.join(" "), false, true);

        if scrolled {
            cx.notify();
        }
    }

    pub(super) fn send_tab_key(&mut self, shift: bool, cx: &mut Context<Self>) {
        let modifiers = if shift {
            TerminalModifiers::SHIFT
        } else {
            TerminalModifiers::empty()
        };

        let changed = self.prepare_for_input();

        self.session.send_key(
            KeyInput {
                key: TerminalKey::Tab,
                action: KeyAction::Press,
                modifiers,
                consumed_modifiers: TerminalModifiers::empty(),
                text: None,
                unshifted_codepoint: Some('\t'),
                composing: false,
            },
            self.option_as_alt(cx),
        );

        if changed {
            cx.notify();
        }
    }

    fn prepare_for_input(&mut self) -> bool {
        let had_selection = self.controller.selection.is_some();
        let scrolled = self.scroll_to_bottom_if_needed();
        self.controller.clear_selection();
        had_selection || scrolled
    }

    fn hovered_block_at(&self, position: Point<Pixels>) -> Option<u64> {
        self.render_state
            .borrow()
            .hit_map
            .hovered_block(position)
            .and_then(|c| c.block_id)
    }

    fn try_report_mouse(
        &self,
        action: MouseAction,
        button: Option<MouseButton>,
        position: Point<Pixels>,
        modifiers: Modifiers,
        frame: &PublishedFrame,
    ) -> bool {
        if !PaneController::should_report_mouse(frame.modes, modifiers.shift) {
            return false;
        }

        let state = self.render_state.borrow();

        let Some((col, row)) = state
            .hit_map
            .hit_test_live_cell(position, frame.cols, frame.rows)
        else {
            return false;
        };

        let cell = state.last_cell;

        self.session.send_mouse(MouseEventInput {
            action,
            button,
            modifiers: gpui_modifiers_to_terminal(modifiers),
            col,
            row,
            cols: frame.cols,
            rows: frame.rows,
            cell_width: cell.width_px.round().max(1.0) as u16,
            cell_height: cell.height_px.round().max(1.0) as u16,
        });

        true
    }

    fn option_as_alt(&self, cx: &App) -> OptionAsAlt {
        if cx.platform_info().os == OperatingSystem::Mac && self.config.option_as_meta {
            OptionAsAlt::True
        } else {
            OptionAsAlt::False
        }
    }
}

/// Commit-only native IME integration:
/// - `selected_text_range` returns `Some(0..0)` so Windows GPUI invokes `bounds_for_range`.
/// - `bounds_for_range` returns the exact cursor cell rectangle (including `bottom_slack` /
///   live list offset) so the OS candidate window tracks the shell cursor.
/// - `replace_text_in_range` forwards committed text straight to the PTY.
impl EntityInputHandler for TerminalPane {
    fn text_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        _adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        None
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}

    fn replace_text_in_range(
        &mut self,
        _range_utf16: Option<Range<usize>>,
        new_text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if new_text.is_empty() {
            return;
        }

        let changed = self.prepare_for_input();
        self.session.send_input(new_text.as_bytes().to_vec());

        if changed {
            cx.notify();
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range_utf16: Option<Range<usize>>,
        _new_text: &str,
        _new_selected_range_utf16: Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        _bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        self.cursor_ime_bounds()
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

fn gpui_modifiers_to_terminal(mods: Modifiers) -> TerminalModifiers {
    let mut out = TerminalModifiers::empty();
    out.set(TerminalModifiers::SHIFT, mods.shift);
    out.set(TerminalModifiers::CTRL, mods.control);
    out.set(TerminalModifiers::ALT, mods.alt);
    out.set(TerminalModifiers::SUPER, mods.platform);
    out
}

fn gpui_button_to_terminal(button: GpuiMouseButton) -> Option<MouseButton> {
    match button {
        GpuiMouseButton::Left => Some(MouseButton::Left),
        GpuiMouseButton::Middle => Some(MouseButton::Middle),
        GpuiMouseButton::Right => Some(MouseButton::Right),
        _ => None,
    }
}

fn unshifted_codepoint(key_name: &str) -> Option<char> {
    let mut chars = key_name.chars();
    let ch = chars.next()?;
    chars.next().is_none().then_some(ch)
}
