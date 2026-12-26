use std::sync::Arc;

use gpui::{AppContext, ClipboardItem, Context, SharedString};
use nmd_terminal::{
    BlockReader, BlockSnapshot, LiveBlockSurface, PublishedFrame, SelectionMode, SelectionPoint,
    SelectionRange, SelectionSurface, UnifiedSurface, expand_logical_line, expand_word,
    extract_selected_text, selection_expand_needs_async,
};

use crate::pane::{TerminalPane, TerminalPaneEvent};

const ASYNC_COPY_ROW_THRESHOLD: usize = 64;

#[derive(Clone, Copy)]
pub(super) enum SelectionExpandOp {
    Start { click_count: usize, alt_held: bool },
    Drag,
}

fn frozen_row_count(blocks: &BlockSnapshot) -> usize {
    blocks.entries().iter().map(|entry| entry.rows).sum()
}

fn extract_text_on_surface(
    frame: &PublishedFrame,
    blocks: &BlockSnapshot,
    reader: &BlockReader,
    is_block_list: bool,
    range: SelectionRange,
) -> String {
    if is_block_list {
        let surface = UnifiedSurface::new(blocks, reader, frame);
        extract_selected_text(&surface, range)
    } else {
        extract_selected_text(frame, range)
    }
}

fn expand_mode_on_surface<S: SelectionSurface>(
    surface: &S,
    point: SelectionPoint,
    mode: SelectionMode,
) -> SelectionRange {
    match mode {
        SelectionMode::Line => expand_logical_line(surface, point),
        _ => expand_word(surface, point),
    }
}

impl TerminalPane {
    /// Extracts currently selected text across frozen blocks and the live viewport.
    pub fn extract_selected_text(&self) -> Option<String> {
        let range = self.controller.selection?;
        let frame = self.session.latest_frame();
        let blocks = self.session.block_snapshot();
        let is_block_list = self.is_block_list(&frame, &blocks);

        let text = extract_text_on_surface(
            &frame,
            &blocks,
            self.session.block_reader(),
            is_block_list,
            range,
        );

        (!text.is_empty()).then_some(text)
    }

    /// Copies the active selection (or the visible screen plain text if nothing is selected).
    /// Selections touching frozen blocks or spanning > 64 rows, and screen-copy fallbacks with
    /// > 64 visible rows, are extracted off the UI thread.
    pub fn copy_selection_or_screen(&mut self, cx: &mut Context<Self>) -> bool {
        let frame = self.session.latest_frame();

        if let Some(range) = self.controller.selection {
            let blocks = self.session.block_snapshot();

            if self.with_selected_text(range, Arc::clone(&frame), blocks, cx, |_this, text, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }) {
                return true;
            }
        }

        self.copy_frame_plain_text(frame, cx)
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        let frame = self.session.latest_frame();
        let blocks = self.session.block_snapshot();

        let total_lines = if self.is_block_list(&frame, &blocks) {
            frozen_row_count(&blocks) + frame.live_block_row_count()
        } else {
            frame.rows_data.len()
        };

        self.controller
            .select_all_lines(total_lines, frame.cols.saturating_sub(1));
        cx.notify();
    }

    pub(crate) fn trigger_custom_action_from_selection(
        &mut self,
        action_id: SharedString,
        cx: &mut Context<Self>,
    ) {
        let Some(range) = self.controller.selection else {
            return;
        };

        let frame = self.session.latest_frame();
        let blocks = self.session.block_snapshot();
        let cwd = self.last_cwd.clone();

        self.with_selected_text(range, frame, blocks, cx, move |_this, output, cx| {
            cx.emit(TerminalPaneEvent::CustomBlockAction {
                action_id,
                command: None,
                cwd,
                exit_code: None,
                output,
            });
        });
    }

    pub(super) fn expand_selection_at(
        &mut self,
        frame: &Arc<PublishedFrame>,
        point: SelectionPoint,
        mode: SelectionMode,
        op: SelectionExpandOp,
        cx: &mut Context<Self>,
    ) {
        let blocks = self.session.block_snapshot();
        let is_block_list = self.is_block_list(frame, &blocks);
        let frozen_lines = frozen_row_count(&blocks);

        if selection_expand_needs_async(
            frame,
            frozen_lines,
            is_block_list,
            point,
            mode,
            ASYNC_COPY_ROW_THRESHOLD,
        ) {
            let is_drag = matches!(op, SelectionExpandOp::Drag);

            if is_drag {
                self.controller.drag.last_point = Some(point);
            } else {
                self.controller
                    .start_pending_expanded_selection(point, mode);
            }

            self.spawn_async_selection_expand(
                Arc::clone(frame),
                blocks,
                is_block_list,
                point,
                mode,
                is_drag,
                cx,
            );

            return;
        }

        self.selection_expand_seq = self.selection_expand_seq.wrapping_add(1);

        // Reuse the checked `frame` and `frozen_lines` snapshot without a `BlockReader`
        // so the synchronous UI path can never acquire or drop a native `BlockRef`.
        match (is_block_list, op) {
            (true, SelectionExpandOp::Drag) => {
                let surface = LiveBlockSurface::new(frame, frozen_lines);
                self.controller.update_selection_drag(&surface, point);
            }
            (
                true,
                SelectionExpandOp::Start {
                    click_count,
                    alt_held,
                },
            ) => {
                let surface = LiveBlockSurface::new(frame, frozen_lines);
                self.controller
                    .start_selection(&surface, point, click_count, alt_held);
            }
            (false, SelectionExpandOp::Drag) => {
                self.controller.update_selection_drag(frame.as_ref(), point);
            }
            (
                false,
                SelectionExpandOp::Start {
                    click_count,
                    alt_held,
                },
            ) => {
                self.controller
                    .start_selection(frame.as_ref(), point, click_count, alt_held);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_async_selection_expand(
        &mut self,
        frame: Arc<PublishedFrame>,
        blocks: Arc<BlockSnapshot>,
        is_block_list: bool,
        point: SelectionPoint,
        mode: SelectionMode,
        is_drag: bool,
        cx: &mut Context<Self>,
    ) {
        self.selection_expand_seq = self.selection_expand_seq.wrapping_add(1);
        let seq = self.selection_expand_seq;
        let reader = self.session.block_reader().clone();

        let bg_task = cx.background_spawn(async move {
            if is_block_list {
                let surface = UnifiedSurface::new(&blocks, &reader, &frame);
                expand_mode_on_surface(&surface, point, mode)
            } else {
                expand_mode_on_surface(frame.as_ref(), point, mode)
            }
        });

        cx.spawn(async move |this, cx| {
            let expanded = bg_task.await;

            let _ = this.update(cx, |pane, cx| {
                if pane.selection_expand_seq != seq {
                    return;
                }

                let prev = pane.controller.selection;

                if is_drag {
                    pane.controller
                        .apply_expanded_selection_drag(point, expanded);
                } else {
                    pane.controller.apply_expanded_selection_start(expanded);
                }

                if pane.controller.selection != prev {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Extracts `range` synchronously when safe (live-only & `<= 64` rows), or offloads to
    /// `background_executor` when touching frozen blocks or large selections.
    /// Returns `true` when non-empty text was handled immediately or an async task was spawned.
    fn with_selected_text<F>(
        &mut self,
        range: SelectionRange,
        frame: Arc<PublishedFrame>,
        blocks: Arc<BlockSnapshot>,
        cx: &mut Context<Self>,
        on_text: F,
    ) -> bool
    where
        F: FnOnce(&mut Self, String, &mut Context<Self>) + 'static,
    {
        let (start, end) = range.ordered();
        let line_span = end.line.saturating_sub(start.line) + 1;
        let is_block_list = self.is_block_list(&frame, &blocks);

        let frozen_rows = if is_block_list {
            frozen_row_count(&blocks)
        } else {
            0
        };

        if line_span > ASYNC_COPY_ROW_THRESHOLD || (is_block_list && start.line < frozen_rows) {
            let reader = self.session.block_reader().clone();

            cx.spawn(async move |weak, cx| {
                let text = cx
                    .background_spawn(async move {
                        extract_text_on_surface(&frame, &blocks, &reader, is_block_list, range)
                    })
                    .await;

                if !text.is_empty() {
                    let _ = weak.update(cx, |this, cx| on_text(this, text, cx));
                }
            })
            .detach();

            return true;
        }

        // Reuse the validated snapshot with `LiveBlockSurface` so a concurrent freeze
        // cannot make this synchronous branch acquire a frozen `BlockRef`.
        let text = if is_block_list {
            let surface = LiveBlockSurface::new(&frame, frozen_rows);
            extract_selected_text(&surface, range)
        } else {
            extract_selected_text(frame.as_ref(), range)
        };

        if text.is_empty() {
            return false;
        }

        on_text(self, text, cx);

        true
    }

    fn copy_frame_plain_text(&self, frame: Arc<PublishedFrame>, cx: &mut Context<Self>) -> bool {
        if frame.rows_data.is_empty() {
            return false;
        }
        if frame.rows_data.len() > ASYNC_COPY_ROW_THRESHOLD {
            cx.spawn(async move |_weak, cx| {
                let text = cx.background_spawn(async move { frame.plain_text() }).await;

                if !text.is_empty() {
                    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string(text)));
                }
            })
            .detach();

            return true;
        }

        let text = frame.plain_text();

        if text.is_empty() {
            return false;
        }

        cx.write_to_clipboard(ClipboardItem::new_string(text));

        true
    }
}
