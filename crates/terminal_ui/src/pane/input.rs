use std::ops::Range;

use gpui::{
    App, Bounds, Context, EntityInputHandler, ExternalPaths, KeyDownEvent, KeyUpEvent, Keystroke,
    Modifiers, MouseButton as GpuiMouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    OperatingSystem, Pixels, Point, ScrollDelta, ScrollEvent, UTF16Selection, Window, px,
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
        _: &mut Window,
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

        let ks = &event.keystroke;
        let key = TerminalKey::from_key_name(&ks.key);
        let mods = gpui_modifiers_to_terminal(ks.modifiers);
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

        // Pure macOS Cmd shortcuts left unhandled by actions must not send stray bytes to the shell.
        if os == OperatingSystem::Mac && ks.modifiers.platform && !ks.modifiers.control {
            return;
        }

        if key == TerminalKey::Unidentified && ks.key_char.as_deref().is_none_or(str::is_empty) {
            return;
        }

        let had_selection = self.controller.selection.is_some();
        self.controller.record_key_press(key);
        self.controller.clear_selection();
        self.scroll_to_bottom();

        let action = if event.is_held {
            KeyAction::Repeat
        } else {
            KeyAction::Press
        };

        self.send_keystroke(ks, key, action, true, cx);
        cx.stop_propagation();

        // Only force an immediate redraw when local selection cleared; PTY echo wakes on output.
        if had_selection {
            cx.notify();
        }
    }

    pub(super) fn handle_key_up(
        &mut self,
        event: &KeyUpEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = TerminalKey::from_key_name(&event.keystroke.key);

        if self.controller.take_key_release(key)
            && self
                .session
                .modes()
                .contains(TerminalModes::REPORT_EVENT_TYPES)
        {
            self.send_keystroke(&event.keystroke, key, KeyAction::Release, false, cx);
        }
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

        let Some(term_btn) = gpui_button_to_terminal(event.button) else {
            return;
        };

        let (pos, mods) = (event.position, event.modifiers);
        let frame = self.session.latest_frame();

        if event.button == GpuiMouseButton::Left
            && nmd_ui::is_primary_modifier(mods, cx.platform_info().os)
            && self.open_link_at_click(pos, &frame, cx)
        {
            return;
        }

        if self.report_mouse(MouseAction::Press, Some(term_btn), pos, mods, &frame) {
            return;
        }

        if event.button == GpuiMouseButton::Right {
            let block_id = self.hovered_block_id(pos);
            let blocks = self.session.block_snapshot();
            self.context_menu_counter = self.context_menu_counter.wrapping_add(1);

            self.context_menu = Some(TerminalContextMenuState {
                position: pos,
                block_id,
                block_has_command: block_id.is_some_and(|id| Self::block_has_command(&blocks, id)),
                transition_key: self.context_menu_counter,
            });

            cx.notify();

            return;
        }

        if event.button != GpuiMouseButton::Left {
            return;
        }

        if !dismissed_menu && event.click_count == 1 && !mods.alt {
            self.pending_block_click = Some(self.hovered_block_id(pos));
        }

        let Some(hit) = self.hit_test(pos, true) else {
            return;
        };

        let prev_selection = self.controller.selection;

        if event.click_count <= 1 {
            self.selection_expand_seq = self.selection_expand_seq.wrapping_add(1);
            self.controller.start_simple_selection(hit.point, mods.alt);
        } else {
            let mode = if event.click_count >= 3 {
                SelectionMode::Line
            } else {
                SelectionMode::Word
            };

            let op = SelectionExpandOp::Start {
                click_count: event.click_count,
                alt_held: mods.alt,
            };
            self.expand_selection_at(&frame, hit.point, mode, op, cx);
        }

        if self.controller.selection != prev_selection {
            cx.notify();
        }
    }

    pub(super) fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (pos, mods) = (event.position, event.modifiers);
        let frame = self.session.latest_frame();

        if self.controller.drag.active {
            let prev = self.controller.selection;

            if let Some(hit) = self.hit_test(pos, true)
                && self.controller.drag.last_point != Some(hit.point)
            {
                let mode = self.controller.drag.mode;

                if matches!(mode, SelectionMode::Char | SelectionMode::Block) {
                    self.controller.update_simple_selection_drag(hit.point);
                } else {
                    self.expand_selection_at(&frame, hit.point, mode, SelectionExpandOp::Drag, cx);
                }
            }

            if self.apply_drag_auto_scroll(pos) || self.controller.selection != prev {
                cx.notify();
            }

            return;
        }

        let button = event.pressed_button.and_then(gpui_button_to_terminal);

        if button.is_some() || frame.modes.contains(TerminalModes::MOUSE_MOTION) {
            let _ = self.report_mouse(MouseAction::Motion, button, pos, mods, &frame);
        }

        if self.update_hovered_link(pos, mods, &frame, cx) {
            cx.notify();
        }
    }

    fn apply_drag_auto_scroll(&mut self, pos: Point<Pixels>) -> bool {
        let ctx = {
            let s = self.render_state.borrow();
            s.hit_map
                .pane_bounds
                .map(|b| (b, s.hit_map.mode, s.last_cell.height_px))
        };

        let Some((bounds, mode, cell_h)) = ctx else {
            return false;
        };

        let delta = match self.controller.drag_auto_scroll(
            f32::from(pos.y),
            f32::from(bounds.top()),
            f32::from(bounds.bottom()),
        ) {
            AutoScrollDir::Up(lines) => -lines,
            AutoScrollDir::Down(lines) => lines,
            AutoScrollDir::None => return false,
        };

        if mode == ViewportMode::BlockList {
            self.list_state.scroll_by(px(delta * cell_h));
        } else {
            self.session.scroll_delta(-(delta.round() as isize));
        }

        true
    }

    pub(super) fn handle_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (pos, mods) = (event.position, event.modifiers);
        let frame = self.session.latest_frame();

        if let Some(btn) = gpui_button_to_terminal(event.button) {
            let _ = self.report_mouse(MouseAction::Release, Some(btn), pos, mods, &frame);
        }

        let mut notify = false;

        if self.controller.drag.active {
            self.controller.finish_selection_drag();
            notify |= self.controller.active_block_id.is_some();
        }

        if event.button == GpuiMouseButton::Left
            && let Some(down) = self.pending_block_click.take()
            && self.controller.selection.is_none()
        {
            let up = self.hovered_block_id(pos);
            notify |= up == down && self.controller.toggle_active_block(up);
        }

        if notify {
            cx.notify();
        }
    }

    pub(crate) fn handle_scroll_wheel(
        &mut self,
        event: &ScrollEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let frame = self.session.latest_frame();

        let (mode, cell, (col, row)) = {
            let s = self.render_state.borrow();
            let hit = s
                .hit_map
                .hit_test_live_cell(event.position, frame.cols, frame.rows)
                .unwrap_or((0, 0));
            (s.hit_map.mode, s.last_cell, hit)
        };

        if mode == ViewportMode::BlockList
            && !PaneController::should_report_mouse(frame.modes, event.modifiers.shift)
        {
            return;
        }

        let delta = match event.delta {
            ScrollDelta::Lines(d) => d.y * 3.0,
            ScrollDelta::Pixels(d) => f32::from(d.y) / cell.height_px.max(1.0),
        };

        let (cw, ch) = cell.cell_size_u16();
        let mods = gpui_modifiers_to_terminal(event.modifiers);

        match self.controller.route_wheel(
            delta,
            &frame,
            col,
            row,
            cw,
            ch,
            mods,
            event.modifiers.shift,
        ) {
            WheelOutcome::None => return,
            WheelOutcome::MouseReport(events) => {
                for ev in events {
                    self.session.send_mouse(ev);
                }
            }
            WheelOutcome::AltScreenArrows(bytes) => self.session.send_input(bytes),
            WheelOutcome::ScrollLines(lines) => self.session.scroll_delta(lines),
        }

        cx.stop_propagation();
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
            .map(|p| escape_path_for_shell(p, shell))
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
        let changed = self.prepare_for_input();

        let modifiers = if shift {
            TerminalModifiers::SHIFT
        } else {
            TerminalModifiers::empty()
        };

        self.send_key_input(
            KeyInput {
                key: TerminalKey::Tab,
                action: KeyAction::Press,
                modifiers,
                consumed_modifiers: TerminalModifiers::empty(),
                text: None,
                unshifted_codepoint: Some('\t'),
                composing: false,
            },
            cx,
        );

        if changed {
            cx.notify();
        }
    }

    fn send_keystroke(
        &self,
        ks: &Keystroke,
        key: TerminalKey,
        action: KeyAction,
        with_text: bool,
        cx: &App,
    ) {
        let modifiers = gpui_modifiers_to_terminal(ks.modifiers);
        let text = with_text.then(|| ks.key_char.clone()).flatten();

        let consumed_modifiers = if text.is_some() && modifiers.contains(TerminalModifiers::SHIFT) {
            TerminalModifiers::SHIFT
        } else {
            TerminalModifiers::empty()
        };

        self.send_key_input(
            KeyInput {
                key,
                action,
                modifiers,
                consumed_modifiers,
                text,
                unshifted_codepoint: unshifted_codepoint(&ks.key),
                composing: false,
            },
            cx,
        );
    }

    fn send_key_input(&self, input: KeyInput, cx: &App) {
        let option_as_alt =
            if cx.platform_info().os == OperatingSystem::Mac && self.config.option_as_meta {
                OptionAsAlt::True
            } else {
                OptionAsAlt::False
            };

        self.session.send_key(input, option_as_alt);
    }

    fn prepare_for_input(&mut self) -> bool {
        let had_selection = self.controller.selection.is_some();
        let scrolled = self.scroll_to_bottom_if_needed();
        self.controller.clear_selection();
        had_selection || scrolled
    }

    fn report_mouse(
        &self,
        action: MouseAction,
        button: Option<MouseButton>,
        pos: Point<Pixels>,
        mods: Modifiers,
        frame: &PublishedFrame,
    ) -> bool {
        if !PaneController::should_report_mouse(frame.modes, mods.shift) {
            return false;
        }

        let s = self.render_state.borrow();

        let Some((col, row)) = s.hit_map.hit_test_live_cell(pos, frame.cols, frame.rows) else {
            return false;
        };

        let (cell_width, cell_height) = s.last_cell.cell_size_u16();

        self.session.send_mouse(MouseEventInput {
            action,
            button,
            modifiers: gpui_modifiers_to_terminal(mods),
            col,
            row,
            cols: frame.cols,
            rows: frame.rows,
            cell_width,
            cell_height,
        });

        true
    }
}

/// Commit-only native IME integration tracking the live shell cursor rectangle.
impl EntityInputHandler for TerminalPane {
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        None
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {}

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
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
        _: Option<Range<usize>>,
        _: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        self.cursor_ime_bounds()
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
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
