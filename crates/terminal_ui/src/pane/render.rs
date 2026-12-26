use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AppContext, Context, CursorStyle, ExternalPaths, InteractiveElement, IntoElement,
    ListAlignment, MouseButton as GpuiMouseButton, ParentElement, Render, Styled, Window, div,
};
use nmd_protocol::terminal::TerminalPromptPosition;
use nmd_terminal::{BlockReader, PaneController, Rgb};
use nmd_ui::{ActiveTheme, Scrollbar};

use crate::block_list::ListOp;
use crate::display_line::{DisplayLine, build_display_line};
use crate::elements::{
    BlockCatalogSnapshot, BlockListElement, FrozenImageFetchRequest, FrozenRowCacheKey,
    FrozenRowFetchRequest, TerminalGridElement, TerminalPaintInput, base_text_run,
    live_rows_for_block_list,
};
use crate::graphics::{DecodedGraphic, decode_graphic_to_render_image};
use crate::overlays::{render_block_action_pill, render_find_bar, render_terminal_context_menu};
use crate::pane::{TerminalPane, TerminalPaneEvent};
use crate::viewport::ViewportMode;
use crate::{
    Clear, Copy, Find, NextBlock, Paste, PrevBlock, SelectAll, SendShiftTab, SendTab, ZoomIn,
    ZoomOut, ZoomReset,
};

type FrozenBlockFlightKey = (u64, u64, Rgb, Rgb);

type DecodedFrozenBlockRows = (
    FrozenBlockFlightKey,
    u16,
    Vec<(FrozenRowCacheKey, DisplayLine)>,
);

type DecodedFrozenBlockImages = (u64, u64, Vec<u32>, Vec<DecodedGraphic>);

fn decode_frozen_fetches(
    reader: &BlockReader,
    row_reqs: Vec<FrozenRowFetchRequest>,
    img_reqs: Vec<FrozenImageFetchRequest>,
) -> (Vec<DecodedFrozenBlockRows>, Vec<DecodedFrozenBlockImages>) {
    let palette = reader.palette();
    let mut decoded_rows = Vec::with_capacity(row_reqs.len());

    for req in row_reqs {
        let block_id = req.handle.id();
        let block_gen = req.handle.generation();
        let flight_key = (block_id, block_gen, req.default_fg, req.default_bg);

        let Some(block_ref) = reader.acquire(req.handle) else {
            decoded_rows.push((flight_key, 0, Vec::new()));
            continue;
        };

        let block_cols = block_ref.cols();
        let mut lines = Vec::with_capacity(req.row_range.len());

        for local_row in req.row_range {
            if let Ok(Some(snapshot_row)) = block_ref.read_row(local_row, &palette) {
                let display = build_display_line(
                    &snapshot_row,
                    block_cols,
                    req.default_fg,
                    req.default_bg,
                    None,
                    (req.default_bg, req.default_fg),
                );

                let cache_key = (
                    block_id,
                    block_gen,
                    local_row,
                    req.default_fg,
                    req.default_bg,
                );
                lines.push((cache_key, display));
            }
        }

        decoded_rows.push((flight_key, block_cols, lines));
    }

    let mut decoded_imgs = Vec::with_capacity(img_reqs.len());

    for req in img_reqs {
        let block_id = req.handle.id();
        let block_gen = req.handle.generation();

        let Some(block_ref) = reader.acquire(req.handle) else {
            decoded_imgs.push((block_id, block_gen, req.image_ids, Vec::new()));
            continue;
        };

        let mut decoded = Vec::with_capacity(req.image_ids.len());

        for &image_id in &req.image_ids {
            if let Some(data) = block_ref.image_pixels(image_id)
                && let Some(image) = decode_graphic_to_render_image(&data)
            {
                decoded.push(DecodedGraphic {
                    id: image_id,
                    image,
                    width: data.width as u32,
                    height: data.height as u32,
                });
            }
        }

        decoded_imgs.push((block_id, block_gen, req.image_ids, decoded));
    }

    (decoded_rows, decoded_imgs)
}

impl TerminalPane {
    pub(crate) fn dispatch_frozen_fetches(
        &mut self,
        row_reqs: Vec<FrozenRowFetchRequest>,
        img_reqs: Vec<FrozenImageFetchRequest>,
        cx: &mut Context<Self>,
    ) {
        if row_reqs.is_empty() && img_reqs.is_empty() {
            return;
        }

        let epoch = self.render_state.borrow().frozen.fetch_epoch;
        let reader = self.session.block_reader().clone();

        cx.spawn(async move |weak, cx| {
            let (row_results, img_results) = cx
                .background_spawn(async move { decode_frozen_fetches(&reader, row_reqs, img_reqs) })
                .await;

            let _ = weak.update(cx, |this, cx| {
                let mut inserted_any = false;

                {
                    let mut state = this.render_state.borrow_mut();

                    if state.frozen.fetch_epoch != epoch {
                        return;
                    }

                    for (flight_key, block_cols, lines) in row_results {
                        state.frozen.in_flight_rows.remove(&flight_key);

                        if block_cols > 0 {
                            state
                                .frozen
                                .block_cols
                                .insert((flight_key.0, flight_key.1), block_cols);
                        }

                        for (cache_key, line) in lines {
                            state.frozen.rows.insert(cache_key, line);
                            inserted_any = true;
                        }
                    }

                    for (block_id, block_gen, requested_ids, decoded) in img_results {
                        for image_id in requested_ids {
                            state
                                .frozen
                                .in_flight_images
                                .remove(&(block_id, block_gen, image_id));
                        }

                        for item in decoded {
                            state.frozen.images.insert_decoded(block_id, item);
                            inserted_any = true;
                        }
                    }
                }

                if inserted_any {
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

        // Measure font cell metrics up front so BlockListMirror uses the current cell height
        // on the very first frame and after zoom changes without scheduling a second refresh.
        let cell_h = self
            .render_state
            .borrow_mut()
            .sync_font_and_theme(&self.config, &self.theme, window)
            .height_px;

        if self.controller.find.open && self.controller.find.dirty {
            self.schedule_find_refresh(true, cx);
        }

        let (mode, catalog, live_rows, has_active_command, active_block_has_command, list_ops) = {
            let blocks = self.session.block_snapshot();
            let mode = self.viewport_mode(&frame, &blocks);

            let (catalog, live_rows, list_ops) = if mode == ViewportMode::BlockList {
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

                (Some(catalog), live_rows, ops)
            } else {
                (None, 0, Vec::new())
            };

            let active = blocks.active_command().is_some();

            let active_block_has_command = active_block_id.is_some_and(|id| {
                blocks
                    .find_by_id(id)
                    .is_some_and(|entry| entry.meta.command.is_some())
            });

            (
                mode,
                catalog,
                live_rows,
                active,
                active_block_has_command,
                list_ops,
            )
        };

        if mode == ViewportMode::BlockList {
            self.apply_block_list_ops(list_ops);
        }

        let paint_input = Rc::new(TerminalPaintInput {
            pane: cx.entity(),
            focus_handle: self.focus_handle.clone(),
            session: self.session.clone(),
            frame: Arc::clone(&frame),
            config: self.config.clone(),
            theme: self.theme.clone(),
            base_run: base_text_run(&self.config, &self.theme),
            focused: self.focused,
            selection: self.controller.selection,
            hovered_link: self.controller.hovered_link.clone(),
            search_index: Arc::clone(&self.controller.find.match_index),
            active_match_index: self.controller.find.active_index,
            render_state: Rc::clone(&self.render_state),
            generations: Rc::clone(&self.generations),
        });

        let canvas = match mode {
            ViewportMode::ClassicGrid => TerminalGridElement::new(paint_input).into_any_element(),
            ViewportMode::BlockList => BlockListElement::new(
                paint_input,
                self.list_state.clone(),
                catalog.expect("BlockList mode always populates catalog"),
                live_rows,
                has_active_command,
            )
            .into_any_element(),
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

        // Overlay 1: Clicked frozen block quick-action pill.
        if let Some(active_id) = active_block_id {
            let chrome_and_top = {
                let state = self.render_state.borrow();
                let pane_top = state
                    .hit_map
                    .pane_bounds
                    .map_or(0.0, |b| f32::from(b.top()));

                state
                    .hit_map
                    .chrome
                    .iter()
                    .find(|c| c.block_id == Some(active_id))
                    .cloned()
                    .map(|c| (c, pane_top))
            };

            if let Some((chrome, pane_top)) = chrome_and_top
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
        }

        // Overlay 2: Unified adaptive light/dark overlay scrollbar via `nmd_ui::Scrollbar`.
        let scrollbar = match mode {
            ViewportMode::BlockList => Scrollbar::for_list(self.list_state.clone()),
            ViewportMode::ClassicGrid => {
                let session = self.session.clone();
                let pane_bounds = self.render_state.borrow().hit_map.pane_bounds;
                let following_tail = frame.scrollbar.offset.saturating_add(frame.scrollbar.len)
                    >= frame.scrollbar.total;

                let mut bar = Scrollbar::custom(
                    frame.scrollbar.total as f32,
                    frame.scrollbar.len as f32,
                    frame.scrollbar.offset as f32,
                    move |target_offset, _cx| {
                        session.scroll_to(target_offset.round().max(0.0) as u64);
                    },
                )
                .following_tail(following_tail);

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

        // Overlay 3: Floating find bar.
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

        // Overlay 4: Right-click context menu.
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
