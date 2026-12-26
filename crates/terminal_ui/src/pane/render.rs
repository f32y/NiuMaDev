use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AppContext, Context, CursorStyle, ExternalPaths, InteractiveElement, IntoElement,
    ListAlignment, MouseButton as GpuiMouseButton, ParentElement, Render, Styled, Window, div,
};
use nmd_protocol::terminal::TerminalPromptPosition;
use nmd_terminal::{ListOp, PaneController};
use nmd_ui::{ActiveTheme, Scrollbar};

use crate::elements::{
    BlockCatalogSnapshot, FrozenFetchBatch, TerminalCanvasShell, TerminalPaintInput, base_text_run,
    decode_frozen_fetches, live_rows_for_block_list,
};
use crate::overlays::{render_block_action_pill, render_find_bar, render_terminal_context_menu};
use crate::paint::RowPaintStyle;
use crate::pane::{TerminalPane, TerminalPaneEvent};
use crate::viewport::ViewportMode;
use crate::{
    Clear, Copy, Find, NextBlock, Paste, PrevBlock, SelectAll, SendShiftTab, SendTab, ZoomIn,
    ZoomOut, ZoomReset,
};

impl TerminalPane {
    pub(crate) fn dispatch_frozen_fetches(
        &mut self,
        batch: FrozenFetchBatch,
        cx: &mut Context<Self>,
    ) {
        if batch.is_empty() {
            return;
        }

        let epoch = self.render_state.borrow().frozen.fetch_epoch;
        let reader = self.session.block_reader().clone();

        cx.spawn(async move |weak, cx| {
            let decoded = cx
                .background_spawn(async move { decode_frozen_fetches(&reader, batch) })
                .await;

            let _ = weak.update(cx, |this, cx| {
                if this
                    .render_state
                    .borrow_mut()
                    .frozen
                    .apply_fetch_results(epoch, decoded)
                {
                    this.notify_if_visible(cx);
                }
            });
        })
        .detach();
    }

    fn apply_block_list_ops(&mut self, ops: Vec<ListOp>) {
        let desired_alignment = alignment_for_prompt(self.config.prompt_position);

        if self.last_alignment != desired_alignment {
            self.last_alignment = desired_alignment;
            self.list_state.set_alignment(desired_alignment);
        }

        for op in ops {
            match op {
                ListOp::Reset(count) => self.list_state.reset(count),
                ListOp::Splice(range, count) => self.list_state.splice(range, count),
                ListOp::RemeasureAll => self.list_state.remeasure(),
                ListOp::Remeasure(range) => self.list_state.remeasure_items(range),
            }
        }
    }
}

impl Render for TerminalPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.attach_window_hooks_once(window, cx);
        let now_focused = self.focus_handle.is_focused(window);

        if now_focused != self.focused {
            self.focused = now_focused;
            if !now_focused {
                self.controller.clear_pressed_keys();
            }
            self.session.send_focus(now_focused);
        }

        if let Some(signal) = &self.wake_signal {
            signal.ack_before_read();
        }

        let frame = self.session.latest_frame();
        let active_block_id = (!self.controller.drag.active && self.context_menu.is_none())
            .then_some(self.controller.active_block_id)
            .flatten();

        // Measure font metrics up front so BlockListMirror uses the current cell height
        // on the first frame and after zoom changes without scheduling a second refresh.
        let cell_h = self
            .render_state
            .borrow_mut()
            .sync_font(&self.config, window)
            .height_px;

        if self.controller.find.open && self.controller.find.dirty {
            self.schedule_find_refresh(true, cx);
        }

        let blocks = self.session.block_snapshot();
        let mode = self.viewport_mode(&frame, &blocks);
        let active_block_has_command =
            active_block_id.is_some_and(|id| Self::block_has_command(&blocks, id));

        let block_list_params = (mode == ViewportMode::BlockList).then(|| {
            let live_rows = live_rows_for_block_list(&frame);
            let ops = self
                .block_list_mirror
                .sync(&blocks, frame.cols, cell_h, live_rows);

            let catalog = match &self.cached_block_catalog {
                Some(existing) if existing.matches(&blocks) => Rc::clone(existing),
                _ => {
                    let fresh = Rc::new(BlockCatalogSnapshot::from_snapshot(&blocks));
                    self.cached_block_catalog = Some(Rc::clone(&fresh));
                    fresh
                }
            };

            self.apply_block_list_ops(ops);

            (catalog, live_rows, blocks.active_command().is_some())
        });

        let paint_input = Rc::new(TerminalPaintInput {
            pane: cx.entity(),
            focus_handle: self.focus_handle.clone(),
            session: self.session.clone(),
            frame: Arc::clone(&frame),
            config: self.config.clone(),
            style: RowPaintStyle {
                base_run: base_text_run(&self.config, &self.theme),
                theme: self.theme.clone(),
                selection: self.controller.selection,
                hovered_link: self.controller.hovered_link.clone(),
                search_index: Arc::clone(&self.controller.find.match_index),
                active_match_index: self.controller.find.active_index,
            },
            focused: self.focused,
            render_state: Rc::clone(&self.render_state),
            generations: Rc::clone(&self.generations),
        });

        let canvas = match block_list_params {
            Some((catalog, live_rows, has_active_command)) => TerminalCanvasShell::block_list(
                paint_input,
                self.list_state.clone(),
                catalog,
                live_rows,
                has_active_command,
            ),
            None => TerminalCanvasShell::grid(paint_input),
        };

        let cursor_style = if self.controller.hovered_link.is_some() {
            CursorStyle::PointingHand
        } else if PaneController::should_report_mouse(frame.modes, false) {
            CursorStyle::Arrow
        } else {
            CursorStyle::IBeam
        };

        let drag_border_color = cx.theme().accent;

        let mut root = div()
            .id("terminal-pane")
            .relative()
            .size_full()
            .overflow_hidden()
            .key_context("Terminal")
            .track_focus(&self.focus_handle)
            .cursor(cursor_style)
            .on_action(cx.listener(|this, _: &Copy, _, cx| {
                this.copy_selection_or_screen(cx);
            }))
            .on_action(cx.listener(|this, _: &Paste, _, cx| this.paste_from_clipboard(cx)))
            .on_action(cx.listener(|this, _: &Clear, _, cx| this.clear_terminal(cx)))
            .on_action(cx.listener(|this, _: &Find, window, cx| this.open_find(window, cx)))
            .on_action(cx.listener(|this, _: &SelectAll, _, cx| this.select_all(cx)))
            .on_action(cx.listener(|this, _: &PrevBlock, _, cx| this.jump_prev_block(cx)))
            .on_action(cx.listener(|this, _: &NextBlock, _, cx| this.jump_next_block(cx)))
            .on_action(cx.listener(|_, _: &ZoomIn, _, cx| cx.emit(TerminalPaneEvent::ZoomIn)))
            .on_action(cx.listener(|_, _: &ZoomOut, _, cx| cx.emit(TerminalPaneEvent::ZoomOut)))
            .on_action(cx.listener(|_, _: &ZoomReset, _, cx| cx.emit(TerminalPaneEvent::ZoomReset)))
            .on_action(cx.listener(|this, _: &SendTab, _, cx| this.send_tab_key(false, cx)))
            .on_action(cx.listener(|this, _: &SendShiftTab, _, cx| this.send_tab_key(true, cx)))
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_key_up(cx.listener(Self::handle_key_up))
            .on_mouse_down(GpuiMouseButton::Left, cx.listener(Self::handle_mouse_down))
            .on_mouse_down(GpuiMouseButton::Right, cx.listener(Self::handle_mouse_down))
            .on_mouse_down(
                GpuiMouseButton::Middle,
                cx.listener(Self::handle_mouse_down),
            )
            .on_mouse_move(cx.listener(Self::handle_mouse_move))
            .on_mouse_up(GpuiMouseButton::Left, cx.listener(Self::handle_mouse_up))
            .on_mouse_up(GpuiMouseButton::Right, cx.listener(Self::handle_mouse_up))
            .on_mouse_up(GpuiMouseButton::Middle, cx.listener(Self::handle_mouse_up))
            .on_scroll(cx.listener(Self::handle_scroll_wheel))
            .drag_over::<ExternalPaths>(move |style, _, _, _| {
                style.border_1().border_color(drag_border_color)
            })
            .on_drop(cx.listener(Self::handle_drop_paths))
            .child(canvas);

        if let Some(active_id) = active_block_id
            && let Some((chrome, pane_top)) = self
                .render_state
                .borrow()
                .hit_map
                .chrome_for_block(active_id)
            && let Some(pill) = render_block_action_pill(
                &chrome,
                pane_top,
                active_block_has_command,
                &self.labels,
                cx,
            )
        {
            root = root.child(pill);
        }

        let scrollbar = match mode {
            ViewportMode::BlockList => Scrollbar::for_list(self.list_state.clone()),
            ViewportMode::ClassicGrid => {
                let session = self.session.clone();
                let pane_bounds = self.render_state.borrow().hit_map.pane_bounds;
                let sb = frame.scrollbar;

                let mut bar = Scrollbar::custom(
                    sb.total as f32,
                    sb.len as f32,
                    sb.offset as f32,
                    move |offset, _| session.scroll_to(offset.round().max(0.0) as u64),
                )
                .following_tail(sb.offset.saturating_add(sb.len) >= sb.total);

                if let Some(bounds) = pane_bounds {
                    bar = bar.scroll_viewport_bounds(bounds);
                }

                bar
            }
        }
        .id(("terminal-scrollbar", cx.entity_id()))
        .thumb_colors(
            self.theme.scrollbar_thumb,
            self.theme.scrollbar_thumb_hover,
            self.theme.scrollbar_thumb_hover,
        )
        .auto_hide(Scrollbar::DEFAULT_AUTO_HIDE_DELAY);

        root = root.child(scrollbar);

        if self.controller.find.open {
            root = root.child(render_find_bar(
                &self.find_input,
                self.controller.find.query.is_empty(),
                self.controller.find.matches.len(),
                self.controller.find.active_index,
                self.controller.find.options.case_sensitive,
                &self.labels,
                cx,
            ));
        }

        if let Some(menu) = &self.context_menu {
            root = root.child(render_terminal_context_menu(
                menu.position,
                menu.transition_key,
                self.controller.selection.is_some(),
                menu.block_id,
                menu.block_has_command,
                &self.labels,
                cx.entity(),
            ));
        }

        root
    }
}

pub(super) fn alignment_for_prompt(position: TerminalPromptPosition) -> ListAlignment {
    match position {
        TerminalPromptPosition::Top => ListAlignment::Top,
        TerminalPromptPosition::Bottom => ListAlignment::Bottom,
    }
}
