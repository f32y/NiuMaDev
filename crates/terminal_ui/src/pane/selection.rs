use std::sync::Arc;

use gpui::{AppContext, ClipboardItem, Context, SharedString};
use nmd_terminal::{
    BlockReader, BlockSnapshot, LiveBlockSurface, PublishedFrame, SelectionLine, SelectionMode,
    SelectionPoint, SelectionRange, SelectionSurface, UnifiedSurface, expand_logical_line,
    expand_word, extract_selected_text, selection_expand_needs_async,
};

use crate::pane::{TerminalPane, TerminalPaneEvent};

const ASYNC_COPY_ROW_THRESHOLD: usize = 64;

#[derive(Clone, Copy)]
pub(super) enum SelectionExpandOp {
    Start { click_count: usize, alt_held: bool },
    Drag,
}

/// Unified selection surface dispatching across `ClassicGrid`, live-only `BlockList`
/// (zero `BlockReader` access on UI thread), and full `UnifiedSurface`.
enum SurfaceView<'a> {
    Grid(&'a PublishedFrame),
    LiveBlock(LiveBlockSurface<'a>),
    Unified(Box<UnifiedSurface<'a>>),
}

impl<'a> SurfaceView<'a> {
    fn sync(frame: &'a PublishedFrame, frozen_lines: usize, is_block_list: bool) -> Self {
        if is_block_list {
            Self::LiveBlock(LiveBlockSurface::new(frame, frozen_lines))
        } else {
            Self::Grid(frame)
        }
    }

    fn full(
        frame: &'a PublishedFrame,
        blocks: &'a BlockSnapshot,
        reader: &'a BlockReader,
        is_block_list: bool,
    ) -> Self {
        if is_block_list {
            Self::Unified(Box::new(UnifiedSurface::new(blocks, reader, frame)))
        } else {
            Self::Grid(frame)
        }
    }
}

impl SelectionSurface for SurfaceView<'_> {
    fn line_count(&self) -> usize {
        match self {
            Self::Grid(s) => s.line_count(),
            Self::LiveBlock(s) => s.line_count(),
            Self::Unified(s) => s.line_count(),
        }
    }

    fn line(&self, index: usize) -> Option<SelectionLine> {
        match self {
            Self::Grid(s) => s.line(index),
            Self::LiveBlock(s) => s.line(index),
            Self::Unified(s) => s.line(index),
        }
    }

    fn begin_batch(&self) {
        if let Self::Unified(s) = self {
            s.begin_batch();
        }
    }

    fn end_batch(&self) {
        if let Self::Unified(s) = self {
            s.end_batch();
        }
    }
}

fn frozen_row_count(blocks: &BlockSnapshot) -> usize {
    blocks.entries().iter().map(|entry| entry.rows).sum()
}

impl TerminalPane {
    /// Extracts currently selected text across frozen blocks and the live viewport.
    pub fn extract_selected_text(&self) -> Option<String> {
        let range = self.controller.selection?;
        let frame = self.session.latest_frame();
        let blocks = self.session.block_snapshot();
        let is_block = self.is_block_list(&frame, &blocks);
        let surface = SurfaceView::full(&frame, &blocks, self.session.block_reader(), is_block);
        let text = extract_selected_text(&surface, range);
        (!text.is_empty()).then_some(text)
    }

    /// Copies the active selection (or the visible screen plain text if nothing is selected).
    /// Selections touching frozen blocks or spanning > 64 rows, and screen-copy fallbacks with
    /// > 64 visible rows, are extracted off the UI thread.
    pub fn copy_selection_or_screen(&mut self, cx: &mut Context<Self>) -> bool {
        let frame = self.session.latest_frame();

        if let Some(range) = self.controller.selection {
            let blocks = self.session.block_snapshot();

            if self.with_selected_text(range, Arc::clone(&frame), blocks, cx, |_, text, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }) {
                return true;
            }
        }

        if frame.rows_data.is_empty() {
            return false;
        }

        self.run_text_action(
            frame.rows_data.len() > ASYNC_COPY_ROW_THRESHOLD,
            cx,
            move || frame.plain_text(),
            |_, text, cx| cx.write_to_clipboard(ClipboardItem::new_string(text)),
        )
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        let frame = self.session.latest_frame();
        let blocks = self.session.block_snapshot();
        let is_block = self.is_block_list(&frame, &blocks);
        let total = SurfaceView::sync(&frame, frozen_row_count(&blocks), is_block).line_count();
        self.controller
            .select_all_lines(total, frame.cols.saturating_sub(1));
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

        self.with_selected_text(range, frame, blocks, cx, move |_, output, cx| {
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
        let is_block = self.is_block_list(frame, &blocks);
        let frozen_lines = frozen_row_count(&blocks);

        if selection_expand_needs_async(
            frame,
            frozen_lines,
            is_block,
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

            self.selection_expand_seq = self.selection_expand_seq.wrapping_add(1);
            let seq = self.selection_expand_seq;
            let frame = Arc::clone(frame);
            let reader = self.session.block_reader().clone();

            cx.spawn(async move |weak, cx| {
                let expanded = cx
                    .background_spawn(async move {
                        let surface = SurfaceView::full(&frame, &blocks, &reader, is_block);

                        match mode {
                            SelectionMode::Line => expand_logical_line(&surface, point),
                            _ => expand_word(&surface, point),
                        }
                    })
                    .await;

                let _ = weak.update(cx, |pane, cx| {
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

            return;
        }

        self.selection_expand_seq = self.selection_expand_seq.wrapping_add(1);
        let surface = SurfaceView::sync(frame, frozen_lines, is_block);

        match op {
            SelectionExpandOp::Drag => self.controller.update_selection_drag(&surface, point),
            SelectionExpandOp::Start {
                click_count,
                alt_held,
            } => self
                .controller
                .start_selection(&surface, point, click_count, alt_held),
        }
    }

    /// Extracts `range` synchronously when safe (live-only & `<= 64` rows), or offloads to
    /// `background_executor` when touching frozen blocks or large selections.
    fn with_selected_text(
        &mut self,
        range: SelectionRange,
        frame: Arc<PublishedFrame>,
        blocks: Arc<BlockSnapshot>,
        cx: &mut Context<Self>,
        on_text: impl FnOnce(&mut Self, String, &mut Context<Self>) + 'static,
    ) -> bool {
        let (start, end) = range.ordered();
        let line_span = end.line.saturating_sub(start.line) + 1;
        let is_block = self.is_block_list(&frame, &blocks);

        let frozen_rows = if is_block {
            frozen_row_count(&blocks)
        } else {
            0
        };

        let needs_async =
            line_span > ASYNC_COPY_ROW_THRESHOLD || (is_block && start.line < frozen_rows);

        if needs_async {
            let reader = self.session.block_reader().clone();

            return self.run_text_action(
                true,
                cx,
                move || {
                    let surface = SurfaceView::full(&frame, &blocks, &reader, is_block);
                    extract_selected_text(&surface, range)
                },
                on_text,
            );
        }

        // Synchronous path stays strictly on `SurfaceView::sync` with zero `BlockReader` access.
        self.run_text_action(
            false,
            cx,
            move || {
                let surface = SurfaceView::sync(&frame, frozen_rows, is_block);
                extract_selected_text(&surface, range)
            },
            on_text,
        )
    }

    fn run_text_action(
        &mut self,
        off_thread: bool,
        cx: &mut Context<Self>,
        extract: impl FnOnce() -> String + Send + 'static,
        on_text: impl FnOnce(&mut Self, String, &mut Context<Self>) + 'static,
    ) -> bool {
        if off_thread {
            cx.spawn(async move |weak, cx| {
                let text = cx.background_spawn(async move { extract() }).await;

                if !text.is_empty() {
                    let _ = weak.update(cx, |this, cx| on_text(this, text, cx));
                }
            })
            .detach();

            return true;
        }

        let text = extract();

        if text.is_empty() {
            return false;
        }

        on_text(self, text, cx);

        true
    }
}
