use std::array;
use std::cell::RefCell;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use gpui::{
    App, AppContext, Bounds, ClipboardItem, Context, CursorStyle, Entity, EntityInputHandler,
    EventEmitter, ExternalPaths, FocusHandle, Focusable, FollowMode, InteractiveElement,
    IntoElement, KeyDownEvent, KeyUpEvent, ListAlignment, ListOffset, ListState, Modifiers,
    MouseButton as GpuiMouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, OperatingSystem,
    ParentElement, Pixels, Point, Render, ScrollDelta, ScrollEvent, SharedString, Styled,
    Subscription, Task, UTF16Selection, Window, div, px,
};
use nmd_protocol::terminal::TerminalPromptPosition;
use nmd_terminal::{
    AutoScrollDir, BlockEntry, KeyAction, KeyGuardDecision, KeyInput, LinkCandidate, LinkTarget,
    LiveBlockSurface, MouseAction, MouseButton, MouseEventInput, OptionAsAlt, PaneController,
    ProgressReport, PublishedFrame, Rgb, RowLinkInput, RowSegment, SearchCache, SearchMatch,
    SearchMatchLocation, SelectionMode, SelectionPoint, TargetPlatform, TerminalEvent,
    TerminalEventReceiver, TerminalKey, TerminalModes, TerminalModifiers, TerminalSession,
    UnifiedSurface, WakeHook, WakeReceiver, WakeSignal, WheelOutcome, build_search_match_index,
    escape_path_for_shell, expand_logical_line, expand_word, extract_selected_text,
    parse_link_candidate, resolve_existing_file, resolve_link, selection_expand_needs_async,
    wake_channel,
};
use nmd_ui::{ActiveTheme, Scrollbar, TextInputEvent, TextInputView};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::block_list::{BlockListMirror, ListOp};
use crate::config::{TerminalActionLabels, TerminalConfig, TerminalTheme};
use crate::display_line::{DisplayLine, build_display_line};
use crate::elements::{
    BlockCatalogSnapshot, BlockListElement, FrozenImageFetchRequest, FrozenRowCacheKey,
    FrozenRowFetchRequest, TerminalGridElement, TerminalPaintInput, TerminalRenderState,
    base_text_run, live_rows_for_block_list,
};
use crate::graphics::{
    DecodedGraphic, GenerationStore, ImageReleases, ReleaseQueue, decode_delta_added,
    decode_graphic_to_render_image,
};
use crate::overlays::{
    BlockPillAction, render_block_action_pill, render_find_bar, render_terminal_context_menu,
};
use crate::viewport::{HitTestResult, HoveredLink, ViewportMode, resolve_viewport_mode};
use crate::{
    Clear, Copy, Find, NextBlock, Paste, PrevBlock, SelectAll, SendShiftTab, SendTab, ZoomIn,
    ZoomOut, ZoomReset,
};

/// Creates a paired `WakeHook` (for `SessionConfig::wake`) and `(WakeSignal, WakeReceiver)`
/// for coalesced `Termio` -> `TerminalPane` UI wakeups.
pub fn create_wake_hook() -> (WakeHook, WakeSignal, WakeReceiver) {
    let (signal, receiver) = wake_channel();
    let hook_signal = signal.clone();

    let hook: WakeHook = Arc::new(move || {
        hook_signal.signal();
    });

    (hook, signal, receiver)
}

/// Host-facing events emitted by `TerminalPane`.
#[derive(Clone, Debug)]
pub enum TerminalPaneEvent {
    TitleChanged(String),
    CwdChanged(String),
    BusyChanged(bool),
    Bell,
    DesktopNotification {
        title: String,
        body: String,
    },
    ProgressReport(ProgressReport),
    Exited(Option<i32>),
    OpenLink(LinkTarget),
    CustomBlockAction {
        action_id: SharedString,
        command: Option<String>,
        cwd: Option<String>,
        exit_code: Option<i32>,
        output: String,
    },
    ZoomIn,
    ZoomOut,
    ZoomReset,
    ClearRequested,
}

const STREAM_FIND_DEBOUNCE: Duration = Duration::from_millis(180);
const LINK_PATH_CACHE_TTL: Duration = Duration::from_secs(5);
const LINK_PATH_CACHE_CAPACITY: usize = 256;
const ASYNC_COPY_ROW_THRESHOLD: usize = 64;

type FrozenBlockFlightKey = (u64, u64, Rgb, Rgb);

type DecodedFrozenBlockRows = (
    FrozenBlockFlightKey,
    u16,
    Vec<(FrozenRowCacheKey, DisplayLine)>,
);

struct TerminalContextMenuState {
    position: Point<Pixels>,
    block_id: Option<u64>,
    block_has_command: bool,
    transition_key: u64,
}

/// UI-side terminal memory caches split between live history rendering and frozen block caches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TerminalPaneMemoryStats {
    pub history_ui_bytes: usize,
    pub block_ui_bytes: usize,
}

/// Reusable GPUI terminal view backed by `nmd_terminal::TerminalSession`.
pub struct TerminalPane {
    session: TerminalSession,
    config: TerminalConfig,
    theme: TerminalTheme,
    labels: TerminalActionLabels,
    focus_handle: FocusHandle,
    list_state: ListState,
    block_list_mirror: BlockListMirror,
    cached_block_catalog: Option<Rc<BlockCatalogSnapshot>>,
    controller: PaneController,
    render_state: Rc<RefCell<TerminalRenderState>>,
    generations: Rc<RefCell<GenerationStore>>,
    release_queue: ReleaseQueue,
    window_hooks_attached: bool,
    find_input: Entity<TextInputView>,
    context_menu: Option<TerminalContextMenuState>,
    context_menu_counter: u64,
    pending_block_click: Option<Option<u64>>,
    last_alignment: ListAlignment,
    last_cwd: Option<String>,
    visible: bool,
    dirty_while_hidden: bool,
    focused: bool,
    wake_signal: Option<WakeSignal>,
    kitty_delta_seq: u64,
    kitty_latest_seq: FxHashMap<u32, u64>,
    kitty_inflight_decodes: usize,
    search_cache: Option<SearchCache>,
    find_search_seq: u64,
    find_debounce_task: Option<Task<()>>,
    find_reschedule_needed: bool,
    find_reschedule_debounced: bool,
    find_clear_cache_pending: bool,
    link_path_cache: FxHashMap<(String, Option<PathBuf>), (Instant, Option<PathBuf>)>,
    link_probe_seq: u64,
    link_probe_task: Option<Task<()>>,
    selection_expand_seq: u64,
    _tasks: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<TerminalPaneEvent> for TerminalPane {}

impl Focusable for TerminalPane {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

macro_rules! with_selection_surface {
    ($pane:expr, $frame:expr, |$surface:ident| $body:block) => {{
        let blocks = $pane.session.block_snapshot();
        let reader = $pane.session.block_reader();

        if resolve_viewport_mode(
            $frame.alt_screen,
            $pane.config.command_blocks,
            blocks.entries().len(),
        ) == ViewportMode::BlockList
        {
            let surface = UnifiedSurface::new(&blocks, reader, $frame);
            let $surface = &surface;
            $body
        } else {
            let $surface = $frame.as_ref();
            $body
        }
    }};
}

impl TerminalPane {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session: TerminalSession,
        mut events: TerminalEventReceiver,
        wake: Option<(WakeSignal, WakeReceiver)>,
        config: TerminalConfig,
        theme: TerminalTheme,
        labels: TerminalActionLabels,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let release_queue: ReleaseQueue = Rc::new(RefCell::new(ImageReleases::default()));

        let render_state = Rc::new(RefCell::new(TerminalRenderState::new(Rc::clone(
            &release_queue,
        ))));

        let generations = Rc::new(RefCell::new(GenerationStore::new(Rc::clone(
            &release_queue,
        ))));

        let alignment = alignment_for_prompt(config.prompt_position);
        let list_state = ListState::new(1, alignment, px(120.0));

        list_state.set_follow_mode(FollowMode::Tail);
        list_state.set_smooth_wheel_enabled(true);

        let placeholder = labels.find_placeholder.clone();

        let find_input = cx.new(|cx| {
            TextInputView::new(cx)
                .placeholder(placeholder)
                .rounded_rect()
                .height(px(26.0))
        });

        let mut subscriptions = Vec::new();

        let find_sub = cx.subscribe(&find_input, |this, _input, event, cx| match event {
            TextInputEvent::Changed(value) => {
                this.controller.set_find_query(value.to_string());
                this.schedule_find_refresh(false, cx);

                cx.notify();
            }
            TextInputEvent::Submit(_) => {
                this.find_next(cx);
            }
            TextInputEvent::Escape => {
                this.close_find_state();

                cx.notify();
            }
        });

        subscriptions.push(find_sub);

        let mut tasks = Vec::new();

        // Pump host/lifecycle/image events from the `Termio` actor onto the GPUI foreground thread,
        // draining any queued burst inside a single entity update.
        let event_task = cx.spawn(async move |weak, cx| {
            while let Some(first) = events.recv().await {
                let mut batch = vec![first];

                while let Some(next) = events.try_recv() {
                    batch.push(next);
                }

                let updated = weak.update(cx, |this, cx| {
                    for event in batch {
                        this.handle_terminal_event(event, cx);
                    }
                });

                if updated.is_err() {
                    break;
                }
            }
        });

        tasks.push(event_task);

        let wake_signal_for_pane = wake.as_ref().map(|(signal, _)| signal.clone());

        if let Some((_wake_signal, mut wake_rx)) = wake {
            let wake_task = cx.spawn(async move |weak, cx| {
                while let Some(_kind) = wake_rx.next().await {
                    let updated = weak.update(cx, |this, cx| {
                        if this.controller.find.open && !this.controller.find.query.is_empty() {
                            this.controller.mark_find_dirty();
                        }

                        this.notify_if_visible(cx);
                    });

                    if updated.is_err() {
                        break;
                    }
                }
            });

            tasks.push(wake_task);
        }

        Self {
            session,
            config,
            theme,
            labels,
            focus_handle,
            list_state,
            block_list_mirror: BlockListMirror::default(),
            cached_block_catalog: None,
            controller: PaneController::default(),
            render_state,
            generations,
            release_queue,
            window_hooks_attached: false,
            find_input,
            context_menu: None,
            context_menu_counter: 0,
            pending_block_click: None,
            last_alignment: alignment,
            last_cwd: None,
            visible: true,
            dirty_while_hidden: false,
            focused: false,
            wake_signal: wake_signal_for_pane,
            kitty_delta_seq: 0,
            kitty_latest_seq: FxHashMap::default(),
            kitty_inflight_decodes: 0,
            search_cache: Some(SearchCache::default()),
            find_search_seq: 0,
            find_debounce_task: None,
            find_reschedule_needed: false,
            find_reschedule_debounced: false,
            find_clear_cache_pending: false,
            link_path_cache: FxHashMap::default(),
            link_probe_seq: 0,
            link_probe_task: None,
            selection_expand_seq: 0,
            _tasks: tasks,
            _subscriptions: subscriptions,
        }
    }

    pub fn config(&self) -> &TerminalConfig {
        &self.config
    }

    pub fn is_focused(&self) -> bool {
        self.focused
    }

    pub fn pending_image_release_count(&self) -> usize {
        self.release_queue.borrow().pending_count()
    }

    /// Estimates UI-side line, glyph, and decoded image caches held by this terminal pane.
    pub fn estimated_ui_memory_bytes(&self) -> TerminalPaneMemoryStats {
        let (history_ui, block_ui) = self.render_state.borrow().estimated_memory_bytes();
        let live_images = self.generations.borrow().estimated_bytes();

        TerminalPaneMemoryStats {
            history_ui_bytes: history_ui.saturating_add(live_images),
            block_ui_bytes: block_ui,
        }
    }

    pub fn find_matches(&self) -> &[SearchMatch] {
        &self.controller.find.matches
    }

    pub fn active_block_id(&self) -> Option<u64> {
        self.controller.active_block_id
    }

    pub fn cursor_ime_bounds(&self) -> Option<Bounds<Pixels>> {
        let frame = self.session.latest_frame();

        self.render_state.borrow().hit_map.cursor_bounds(&frame)
    }

    pub fn set_config(&mut self, config: TerminalConfig, cx: &mut Context<Self>) {
        if self.config == config {
            return;
        }

        if self.config.command_blocks != config.command_blocks {
            self.session.set_command_blocks(config.command_blocks);
        }

        if self.config.cursor_shape != config.cursor_shape {
            self.session.set_cursor_shape(config.cursor_shape);
        }

        self.config = config;

        self.notify_if_visible(cx);
    }

    pub fn set_theme(&mut self, theme: TerminalTheme, cx: &mut Context<Self>) {
        if self.theme == theme {
            return;
        }

        self.session.set_palette(theme.palette);
        self.render_state.borrow_mut().invalidate_theme();

        self.theme = theme;

        self.notify_if_visible(cx);
    }

    pub fn set_labels(&mut self, labels: TerminalActionLabels, cx: &mut Context<Self>) {
        if self.labels == labels {
            return;
        }

        let placeholder = labels.find_placeholder.clone();

        self.find_input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, cx);
        });

        self.labels = labels;

        self.notify_if_visible(cx);
    }

    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.visible != visible {
            self.visible = visible;

            self.session.set_visible(visible);

            if visible && self.dirty_while_hidden {
                self.dirty_while_hidden = false;

                cx.notify();
            }
        }
    }

    fn notify_if_visible(&mut self, cx: &mut Context<Self>) {
        if self.visible {
            cx.notify();
        } else {
            self.dirty_while_hidden = true;
        }
    }

    /// Inserts a command string into the terminal without pressing Enter, encoding on the `Termio`
    /// actor thread so `ghostty_paste_encode` FFI never runs on the UI thread.
    pub fn paste_command_without_executing(&self, command: &str) {
        if !command.is_empty() {
            self.session
                .paste_command_without_executing(command.to_string());
        }
    }

    /// Extracts currently selected text across frozen blocks and the live viewport.
    pub fn extract_selected_text(&self) -> Option<String> {
        let range = self.controller.selection?;
        let frame = self.session.latest_frame();

        let text = with_selection_surface!(self, &frame, |surface| {
            extract_selected_text(surface, range)
        });

        (!text.is_empty()).then_some(text)
    }

    fn selection_needs_async_extract(
        &self,
        range: nmd_terminal::SelectionRange,
        frame: &PublishedFrame,
        blocks: &nmd_terminal::BlockSnapshot,
    ) -> bool {
        let (start, end) = range.ordered();
        let line_span = end.line.saturating_sub(start.line) + 1;

        if line_span > ASYNC_COPY_ROW_THRESHOLD {
            return true;
        }

        if resolve_viewport_mode(
            frame.alt_screen,
            self.config.command_blocks,
            blocks.entries().len(),
        ) == ViewportMode::BlockList
        {
            let frozen_rows: usize = blocks.entries().iter().map(|e| e.rows).sum();

            if start.line < frozen_rows {
                return true;
            }
        }

        false
    }

    fn extract_live_selected_text(
        &self,
        range: nmd_terminal::SelectionRange,
        frame: &PublishedFrame,
        blocks: &nmd_terminal::BlockSnapshot,
    ) -> Option<String> {
        let is_block_list = resolve_viewport_mode(
            frame.alt_screen,
            self.config.command_blocks,
            blocks.entries().len(),
        ) == ViewportMode::BlockList;

        let text = if is_block_list {
            let frozen_lines: usize = blocks.entries().iter().map(|entry| entry.rows).sum();
            let surface = LiveBlockSurface::new(frame, frozen_lines);

            extract_selected_text(&surface, range)
        } else {
            extract_selected_text(frame, range)
        };

        (!text.is_empty()).then_some(text)
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_async_selection_expand(
        &mut self,
        frame: Arc<PublishedFrame>,
        blocks: Arc<nmd_terminal::BlockSnapshot>,
        is_block_list: bool,
        point: SelectionPoint,
        mode: SelectionMode,
        is_drag: bool,
        cx: &mut Context<Self>,
    ) {
        self.selection_expand_seq = self.selection_expand_seq.wrapping_add(1);

        let seq = self.selection_expand_seq;
        let reader = self.session.block_reader().clone();

        let bg_task = cx.background_executor().spawn(async move {
            if is_block_list {
                let surface = UnifiedSurface::new(&blocks, &reader, &frame);

                match mode {
                    SelectionMode::Line => expand_logical_line(&surface, point),
                    _ => expand_word(&surface, point),
                }
            } else {
                match mode {
                    SelectionMode::Line => expand_logical_line(frame.as_ref(), point),
                    _ => expand_word(frame.as_ref(), point),
                }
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

    /// Copies the active selection (or the visible screen plain text if nothing is selected).
    /// Selections touching frozen blocks or spanning > 64 rows, and screen-copy fallbacks with
    /// > 64 visible rows, are extracted off the UI thread.
    pub fn copy_selection_or_screen(&mut self, cx: &mut Context<Self>) -> bool {
        let frame = self.session.latest_frame();

        if let Some(range) = self.controller.selection {
            let blocks = self.session.block_snapshot();

            if self.selection_needs_async_extract(range, &frame, &blocks) {
                let reader = self.session.block_reader().clone();
                let command_blocks = self.config.command_blocks;

                cx.spawn(async move |_weak, cx| {
                    let text = cx
                        .background_executor()
                        .spawn(async move {
                            if resolve_viewport_mode(
                                frame.alt_screen,
                                command_blocks,
                                blocks.entries().len(),
                            ) == ViewportMode::BlockList
                            {
                                let surface = UnifiedSurface::new(&blocks, &reader, &frame);

                                extract_selected_text(&surface, range)
                            } else {
                                extract_selected_text(frame.as_ref(), range)
                            }
                        })
                        .await;

                    if !text.is_empty() {
                        cx.update(|cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                        });
                    }
                })
                .detach();

                return true;
            }

            // Reuse the validated snapshot with `LiveBlockSurface` so a concurrent freeze
            // cannot make this synchronous branch acquire a frozen `BlockRef`.
            if let Some(text) = self.extract_live_selected_text(range, &frame, &blocks) {
                cx.write_to_clipboard(ClipboardItem::new_string(text));

                return true;
            }
        }

        self.copy_frame_plain_text(frame, cx)
    }

    fn copy_frame_plain_text(&self, frame: Arc<PublishedFrame>, cx: &mut Context<Self>) -> bool {
        if frame.rows_data.is_empty() {
            return false;
        }

        if frame.rows_data.len() > ASYNC_COPY_ROW_THRESHOLD {
            cx.spawn(async move |_weak, cx| {
                let text = cx
                    .background_executor()
                    .spawn(async move { frame.plain_text() })
                    .await;

                if !text.is_empty() {
                    cx.update(|cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    });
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

    pub fn paste_from_clipboard(&mut self, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };

        let Some(text) = item.text() else {
            return;
        };

        if text.is_empty() {
            return;
        }

        let had_selection = self.controller.selection.is_some();
        let scrolled = self.scroll_to_bottom_if_needed();

        self.controller.clear_selection();
        self.session.paste_text(text, true, true);

        if had_selection || scrolled {
            cx.notify();
        }
    }

    pub fn clear_terminal(&mut self, cx: &mut Context<Self>) {
        self.controller.clear_selection();

        self.controller.active_block_id = None;

        self.controller.search_cache.clear();

        if let Some(cache) = self.search_cache.as_mut() {
            cache.clear();
        } else {
            self.find_clear_cache_pending = true;
        }

        self.find_search_seq = self.find_search_seq.wrapping_add(1);
        self.find_debounce_task = None;
        self.find_reschedule_needed = false;

        self.pending_block_click = None;
        self.link_probe_seq = self.link_probe_seq.wrapping_add(1);
        self.link_probe_task = None;

        self.link_path_cache.clear();

        {
            let mut state = self.render_state.borrow_mut();

            state.frozen_images.clear();
            state.frozen_rows.clear();
            state.frozen_block_cols.clear();

            state.frozen_fetch_epoch = state.frozen_fetch_epoch.wrapping_add(1);

            state.in_flight_frozen_rows.clear();
            state.in_flight_frozen_images.clear();
            state.pending_frozen_row_fetches.clear();
            state.pending_frozen_image_fetches.clear();
            state.live_scrollback_rows.clear();

            state.last_live_scrollback_request = None;
        }

        self.kitty_delta_seq = self.kitty_delta_seq.wrapping_add(1);

        self.kitty_latest_seq.clear();

        self.session.clear();
        self.list_state.scroll_to_end();

        cx.emit(TerminalPaneEvent::ClearRequested);
        cx.notify();
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        let frame = self.session.latest_frame();
        let blocks = self.session.block_snapshot();

        let total_lines = if resolve_viewport_mode(
            frame.alt_screen,
            self.config.command_blocks,
            blocks.entries().len(),
        ) == ViewportMode::BlockList
        {
            let frozen_lines: usize = blocks.entries().iter().map(|entry| entry.rows).sum();

            frozen_lines + frame.live_block_row_count()
        } else {
            frame.rows_data.len()
        };

        self.controller
            .select_all_lines(total_lines, frame.cols.saturating_sub(1));

        cx.notify();
    }

    pub fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.controller.open_find();
        self.schedule_find_refresh(false, cx);

        let input_focus = self.find_input.read(cx).focus_handle(cx);

        window.focus(&input_focus, cx);

        self.find_input.update(cx, |input, cx| {
            input.select_all_text(window, cx);
        });

        cx.notify();
    }

    fn close_find_state(&mut self) {
        self.controller.close_find();

        self.find_search_seq = self.find_search_seq.wrapping_add(1);
        self.find_debounce_task = None;
        self.find_reschedule_needed = false;
    }

    pub fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_find_state();
        window.focus(&self.focus_handle, cx);

        cx.notify();
    }

    pub fn set_find_query(&mut self, query: impl Into<String>, cx: &mut Context<Self>) {
        let query = query.into();

        self.controller.open_find();
        self.controller.set_find_query(query.clone());

        self.find_input.update(cx, |input, cx| {
            input.set_value(&query, cx);
        });

        if self.controller.find.dirty {
            self.schedule_find_refresh(false, cx);
        }

        cx.notify();
    }

    pub(crate) fn toggle_find_case(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.controller.toggle_find_case();
        self.schedule_find_refresh(false, cx);

        cx.notify();
    }

    pub(crate) fn find_next(&mut self, cx: &mut Context<Self>) {
        if self.controller.find.dirty {
            self.schedule_find_refresh(false, cx);
        }

        if let Some(matched) = self.controller.find_next() {
            self.reveal_search_match(matched);

            cx.notify();
        }
    }

    pub(crate) fn find_prev(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.controller.find.dirty {
            self.schedule_find_refresh(false, cx);
        }

        if let Some(matched) = self.controller.find_prev() {
            self.reveal_search_match(matched);

            cx.notify();
        }
    }

    pub fn jump_prev_block(&mut self, cx: &mut Context<Self>) {
        let count = self.session.block_snapshot().entries().len();

        if count == 0 {
            return;
        }

        let current_top = self.list_state.logical_scroll_top().item_ix;
        let target = current_top.saturating_sub(1).min(count - 1);

        self.list_state.scroll_to(ListOffset {
            item_ix: target,
            offset_in_item: px(0.0),
        });

        cx.notify();
    }

    pub fn jump_next_block(&mut self, cx: &mut Context<Self>) {
        let count = self.session.block_snapshot().entries().len();

        if count == 0 {
            return;
        }

        let current_top = self.list_state.logical_scroll_top().item_ix;
        let target = (current_top + 1).min(count);

        if target >= count {
            self.list_state.scroll_to_end();
        } else {
            self.list_state.scroll_to(ListOffset {
                item_ix: target,
                offset_in_item: px(0.0),
            });
        }

        cx.notify();
    }

    pub(crate) fn handle_block_pill_action(
        &mut self,
        block_id: u64,
        action: BlockPillAction,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entry: Option<BlockEntry> = self.session.block_snapshot().find_by_id(block_id).cloned();

        let Some(entry) = entry else {
            return;
        };

        match action {
            BlockPillAction::CopyCommand => {
                if let Some(cmd) = entry.meta.command {
                    cx.write_to_clipboard(ClipboardItem::new_string(cmd));
                }
            }
            BlockPillAction::CopyOutput => {
                let handle = entry.handle;
                let reader = self.session.block_reader().clone();

                cx.spawn(async move |_weak, cx| {
                    let output = cx
                        .background_executor()
                        .spawn(async move {
                            let block_ref = reader.acquire(handle)?;

                            block_ref.format_plain().ok()
                        })
                        .await;

                    if let Some(output) = output {
                        cx.update(|cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(output));
                        });
                    }
                })
                .detach();
            }
            BlockPillAction::Rerun => {
                if let Some(cmd) = entry.meta.command {
                    let mut payload = cmd.into_bytes();

                    payload.push(b'\r');

                    self.controller.active_block_id = None;

                    self.scroll_to_bottom();
                    self.session.send_input(payload);

                    cx.notify();
                }
            }
            BlockPillAction::CustomAction(action_id) => {
                let handle = entry.handle;
                let reader = self.session.block_reader().clone();
                let command = entry.meta.command;
                let cwd = entry.meta.cwd.or_else(|| self.last_cwd.clone());
                let exit_code = entry.meta.exit_code;

                cx.spawn(async move |weak, cx| {
                    let output = cx
                        .background_executor()
                        .spawn(async move {
                            reader
                                .acquire(handle)
                                .and_then(|block_ref| block_ref.format_plain().ok())
                                .unwrap_or_default()
                        })
                        .await;

                    let _ = weak.update(cx, |_this, cx| {
                        cx.emit(TerminalPaneEvent::CustomBlockAction {
                            action_id,
                            command,
                            cwd,
                            exit_code,
                            output,
                        });
                    });
                })
                .detach();
            }
        }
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

        if self.selection_needs_async_extract(range, &frame, &blocks) {
            let reader = self.session.block_reader().clone();
            let command_blocks = self.config.command_blocks;
            let cwd = self.last_cwd.clone();

            cx.spawn(async move |weak, cx| {
                let output = cx
                    .background_executor()
                    .spawn(async move {
                        if resolve_viewport_mode(
                            frame.alt_screen,
                            command_blocks,
                            blocks.entries().len(),
                        ) == ViewportMode::BlockList
                        {
                            let surface = UnifiedSurface::new(&blocks, &reader, &frame);

                            extract_selected_text(&surface, range)
                        } else {
                            extract_selected_text(frame.as_ref(), range)
                        }
                    })
                    .await;

                if !output.is_empty() {
                    let _ = weak.update(cx, |_this, cx| {
                        cx.emit(TerminalPaneEvent::CustomBlockAction {
                            action_id,
                            command: None,
                            cwd,
                            exit_code: None,
                            output,
                        });
                    });
                }
            })
            .detach();

            return;
        }

        let Some(output) = self.extract_live_selected_text(range, &frame, &blocks) else {
            return;
        };

        cx.emit(TerminalPaneEvent::CustomBlockAction {
            action_id,
            command: None,
            cwd: self.last_cwd.clone(),
            exit_code: None,
            output,
        });
    }

    pub(crate) fn dismiss_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.context_menu.take().is_some() {
            cx.notify();
        }
    }

    fn handle_terminal_event(&mut self, event: TerminalEvent, cx: &mut Context<Self>) {
        match event {
            TerminalEvent::FrameReady => {
                // When a coalescing wake channel is attached, `wake_task` already drives frame
                // redraws and find invalidation; skip duplicate `notify()` here.
                if self.wake_signal.is_some() {
                    return;
                }

                if self.controller.find.open && !self.controller.find.query.is_empty() {
                    self.controller.mark_find_dirty();
                }

                self.notify_if_visible(cx);
            }
            TerminalEvent::TitleChanged(title) => {
                cx.emit(TerminalPaneEvent::TitleChanged(title));
            }
            TerminalEvent::CwdChanged(cwd) => {
                self.last_cwd = Some(cwd.clone());

                cx.emit(TerminalPaneEvent::CwdChanged(cwd));
            }
            TerminalEvent::BusyChanged(busy) => {
                cx.emit(TerminalPaneEvent::BusyChanged(busy));
            }
            TerminalEvent::Bell => {
                cx.emit(TerminalPaneEvent::Bell);
            }
            TerminalEvent::ClipboardWrite(_kind, text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
            TerminalEvent::DesktopNotification { title, body } => {
                cx.emit(TerminalPaneEvent::DesktopNotification { title, body });
            }
            TerminalEvent::ProgressReport(report) => {
                cx.emit(TerminalPaneEvent::ProgressReport(report));
            }
            TerminalEvent::AltScreenChanged(_) => {
                self.controller.clear_selection();

                self.controller.hovered_link = None;
                self.controller.last_link_probe = None;
                self.controller.active_block_id = None;
                self.pending_block_click = None;

                self.notify_if_visible(cx);
            }
            TerminalEvent::PromptBoundaryTrusted(_) => {}
            TerminalEvent::PromptStarted
            | TerminalEvent::CommandStarted(_)
            | TerminalEvent::CommandFinished(_) => {
                self.notify_if_visible(cx);
            }
            TerminalEvent::BlocksChanged => {
                self.controller.last_link_probe = None;

                if let Some(active_id) = self.controller.active_block_id
                    && self
                        .session
                        .block_snapshot()
                        .find_by_id(active_id)
                        .is_none()
                {
                    self.controller.active_block_id = None;
                }

                {
                    let mut state = self.render_state.borrow_mut();

                    state.live_scrollback_rows.clear();

                    state.last_live_scrollback_request = None;
                }

                let needs_prune = {
                    let state = self.render_state.borrow();

                    !state.frozen_images.is_empty() || !state.frozen_rows.is_empty()
                };

                if needs_prune {
                    let live_ids: FxHashSet<u64> = self
                        .session
                        .block_snapshot()
                        .entries()
                        .iter()
                        .map(|entry| entry.handle.id())
                        .collect();

                    let mut state = self.render_state.borrow_mut();

                    state.frozen_images.retain_blocks(&live_ids);
                    state.frozen_rows.retain_blocks(&live_ids);

                    state
                        .frozen_block_cols
                        .retain(|(block_id, _), _| live_ids.contains(block_id));

                    state
                        .in_flight_frozen_rows
                        .retain(|(block_id, ..), _| live_ids.contains(block_id));

                    state
                        .in_flight_frozen_images
                        .retain(|(block_id, ..)| live_ids.contains(block_id));
                }

                if self.controller.find.open && !self.controller.find.query.is_empty() {
                    self.controller.mark_find_dirty();
                }

                self.notify_if_visible(cx);
            }
            TerminalEvent::ImageDelta(delta) => {
                self.kitty_delta_seq = self.kitty_delta_seq.wrapping_add(1);

                let seq = self.kitty_delta_seq;

                for &(id, _) in &delta.added {
                    self.kitty_latest_seq.insert(id, seq);
                }

                for &id in &delta.removed {
                    self.kitty_latest_seq.insert(id, seq);
                }

                if !delta.removed.is_empty() {
                    self.generations.borrow_mut().remove_ids(&delta.removed);
                }

                if delta.added.is_empty() {
                    if self.kitty_inflight_decodes == 0
                        && !self.generations.borrow().has_live_images()
                    {
                        self.kitty_latest_seq.clear();
                    }

                    if !delta.removed.is_empty() {
                        self.notify_if_visible(cx);
                    }

                    return;
                }

                self.kitty_inflight_decodes += 1;

                let added = delta.added;

                cx.spawn(async move |weak, cx| {
                    let decoded = cx
                        .background_executor()
                        .spawn(async move { decode_delta_added(&added) })
                        .await;

                    let _ = weak.update(cx, |this, cx| {
                        this.kitty_inflight_decodes = this.kitty_inflight_decodes.saturating_sub(1);

                        let mut inserted_any = false;

                        {
                            let mut store = this.generations.borrow_mut();

                            for item in decoded {
                                if this.kitty_latest_seq.get(&item.id).copied() == Some(seq) {
                                    store.insert_decoded(item);

                                    inserted_any = true;
                                }
                            }
                        }

                        if this.kitty_inflight_decodes == 0
                            && !this.generations.borrow().has_live_images()
                        {
                            this.kitty_latest_seq.clear();
                        }

                        if inserted_any {
                            this.notify_if_visible(cx);
                        }
                    });
                })
                .detach();
            }
            TerminalEvent::Exited(code) => {
                cx.emit(TerminalPaneEvent::Exited(code));
            }
        }
    }

    pub(crate) fn dispatch_frozen_fetches(
        &mut self,
        row_reqs: Vec<FrozenRowFetchRequest>,
        img_reqs: Vec<FrozenImageFetchRequest>,
        cx: &mut Context<Self>,
    ) {
        if row_reqs.is_empty() && img_reqs.is_empty() {
            return;
        }

        let epoch = self.render_state.borrow().frozen_fetch_epoch;
        let reader = self.session.block_reader().clone();

        cx.spawn(async move |weak, cx| {
            let (row_results, img_results) = cx
                .background_executor()
                .spawn(async move {
                    let palette = reader.palette();

                    let mut decoded_rows: Vec<DecodedFrozenBlockRows> =
                        Vec::with_capacity(row_reqs.len());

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
                            if let Ok(Some(snapshot_row)) = block_ref.read_row(local_row, &palette)
                            {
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

                        drop(block_ref);

                        decoded_rows.push((flight_key, block_cols, lines));
                    }

                    let mut decoded_imgs: Vec<(u64, u64, Vec<u32>, Vec<DecodedGraphic>)> =
                        Vec::with_capacity(img_reqs.len());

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

                        drop(block_ref);

                        decoded_imgs.push((block_id, block_gen, req.image_ids, decoded));
                    }

                    (decoded_rows, decoded_imgs)
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                let mut inserted_any = false;

                {
                    let mut state = this.render_state.borrow_mut();

                    if state.frozen_fetch_epoch != epoch {
                        return;
                    }

                    for (flight_key, block_cols, lines) in row_results {
                        state.in_flight_frozen_rows.remove(&flight_key);

                        if block_cols > 0 {
                            state
                                .frozen_block_cols
                                .insert((flight_key.0, flight_key.1), block_cols);
                        }

                        for (cache_key, line) in lines {
                            state.frozen_rows.insert(cache_key, line);

                            inserted_any = true;
                        }
                    }

                    for (block_id, block_gen, requested_ids, decoded) in img_results {
                        for image_id in requested_ids {
                            state
                                .in_flight_frozen_images
                                .remove(&(block_id, block_gen, image_id));
                        }

                        for item in decoded {
                            state.frozen_images.insert_decoded(block_id, item);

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

    fn schedule_find_refresh(&mut self, debounced: bool, cx: &mut Context<Self>) {
        if !self.controller.find.open {
            return;
        }

        if self.controller.find.query.is_empty() {
            self.find_search_seq = self.find_search_seq.wrapping_add(1);
            self.find_debounce_task = None;
            self.find_reschedule_needed = false;

            self.controller.find.matches.clear();

            self.controller.find.match_index = Arc::default();
            self.controller.find.active_index = None;
            self.controller.find.dirty = false;

            return;
        }

        if debounced {
            if self.find_debounce_task.is_some() {
                return;
            }

            if self.search_cache.is_none() {
                self.find_reschedule_needed = true;
                self.find_reschedule_debounced = true;

                return;
            }

            self.find_debounce_task = Some(cx.spawn(async move |weak, cx| {
                cx.background_executor().timer(STREAM_FIND_DEBOUNCE).await;

                let _ = weak.update(cx, |this, cx| {
                    this.find_debounce_task = None;

                    if this.controller.find.open && this.controller.find.dirty {
                        this.launch_find_worker(cx);
                    }
                });
            }));

            return;
        }

        self.find_debounce_task = None;

        self.launch_find_worker(cx);
    }

    fn launch_find_worker(&mut self, cx: &mut Context<Self>) {
        if !self.controller.find.open || self.controller.find.query.is_empty() {
            return;
        }

        let Some(mut cache) = self.search_cache.take() else {
            self.find_reschedule_needed = true;
            self.find_reschedule_debounced = false;

            return;
        };

        self.find_search_seq = self.find_search_seq.wrapping_add(1);
        self.controller.find.dirty = false;

        let seq = self.find_search_seq;
        let query = self.controller.find.query.clone();
        let options = self.controller.find.options;
        let blocks = self.session.block_snapshot();
        let reader = self.session.block_reader().clone();
        let frame = self.session.latest_frame();

        cx.spawn(async move |weak, cx| {
            let (mut cache, matches, match_index) = cx
                .background_executor()
                .spawn(async move {
                    let matches = cache.search(&query, options, &blocks, &reader, &frame);
                    let index = Arc::new(build_search_match_index(&matches));

                    (cache, matches, index)
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                if this.find_clear_cache_pending {
                    cache.clear();

                    this.find_clear_cache_pending = false;
                }

                this.search_cache = Some(cache);

                if this.controller.find.open && this.find_search_seq == seq {
                    this.controller.apply_find_results(matches, match_index);
                    this.notify_if_visible(cx);
                }

                if this.find_reschedule_needed {
                    let debounced = this.find_reschedule_debounced;

                    this.find_reschedule_needed = false;
                    this.find_reschedule_debounced = false;

                    if this.controller.find.open && !this.controller.find.query.is_empty() {
                        this.schedule_find_refresh(debounced, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn reveal_search_match(&mut self, matched: SearchMatch) {
        match matched.location {
            SearchMatchLocation::FrozenBlock { block_id, row } => {
                let blocks = self.session.block_snapshot();

                if let Some(ix) = blocks
                    .entries()
                    .iter()
                    .position(|entry| entry.handle.id() == block_id)
                {
                    let cell_h = self.render_state.borrow().last_cell.height_px;

                    self.list_state.scroll_to(ListOffset {
                        item_ix: ix,
                        offset_in_item: px(row as f32 * cell_h),
                    });
                }
            }
            SearchMatchLocation::LiveViewport { row } => {
                let frame = self.session.latest_frame();
                let scrollback = frame.live_scrollback_rows();

                if scrollback > 0 && row < scrollback {
                    let live_ix = self.session.block_snapshot().entries().len();
                    let cell_h = self.render_state.borrow().last_cell.height_px;

                    self.list_state.scroll_to(ListOffset {
                        item_ix: live_ix,
                        offset_in_item: px(row as f32 * cell_h),
                    });
                } else {
                    self.list_state.scroll_to_end();
                }
            }
        }
    }

    fn scroll_to_bottom(&mut self) {
        self.session.scroll_to_bottom();
        self.list_state.scroll_to_end();
    }

    fn scroll_to_bottom_if_needed(&mut self) -> bool {
        let was_scrolled_up = !self.list_state.is_following_tail()
            || !self.list_state.is_scrolled_to_end().unwrap_or(true)
            || {
                let frame = self.session.latest_frame();
                let max_off = frame.scrollbar.total.saturating_sub(frame.scrollbar.len);

                frame.scrollbar.offset < max_off
            };

        self.scroll_to_bottom();

        was_scrolled_up
    }

    fn handle_blur(&mut self, cx: &mut Context<Self>) {
        let was_focused = self.focused;

        self.focused = false;

        self.controller.clear_pressed_keys();

        if was_focused {
            self.session.send_focus(false);

            cx.notify();
        }
    }

    fn attach_window_hooks_once(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.window_hooks_attached {
            return;
        }

        self.window_hooks_attached = true;

        // Detach a window-owned Kitty atlas release drain so dropped `ImageGeneration`s
        // release GPU textures via `window.drop_image` even if this pane is hidden or destroyed.
        if let Some(mut rx) = self.release_queue.borrow_mut().attach() {
            window
                .spawn(cx, async move |cx| {
                    while let Some(image) = rx.next().await {
                        let _ = cx.update(|window, _app| {
                            let _ = window.drop_image(image);
                        });
                    }
                })
                .detach();
        }

        let focus_sub = cx.on_focus(&self.focus_handle, window, |this, _window, cx| {
            if !this.focused {
                this.focused = true;

                this.session.send_focus(true);

                cx.notify();
            }
        });

        let blur_sub = cx.on_blur(&self.focus_handle, window, |this, _window, cx| {
            this.handle_blur(cx);
        });

        self._subscriptions.push(focus_sub);
        self._subscriptions.push(blur_sub);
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

    fn handle_key_down(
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

        let consumed_mods = if text.is_some() && mods.contains(TerminalModifiers::SHIFT) {
            TerminalModifiers::SHIFT
        } else {
            TerminalModifiers::empty()
        };

        let key_input = KeyInput {
            key,
            action,
            modifiers: mods,
            consumed_modifiers: consumed_mods,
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

    fn handle_key_up(&mut self, event: &KeyUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let key = TerminalKey::from_key_name(&event.keystroke.key);

        if !self.controller.take_key_release(key) {
            return;
        }

        let modes = self.session.modes();

        if !modes.contains(TerminalModes::REPORT_EVENT_TYPES) {
            return;
        }

        let mods = gpui_modifiers_to_terminal(event.keystroke.modifiers);

        let key_input = KeyInput {
            key,
            action: KeyAction::Release,
            modifiers: mods,
            consumed_modifiers: TerminalModifiers::empty(),
            text: None,
            unshifted_codepoint: unshifted_codepoint(&event.keystroke.key),
            composing: false,
        };

        self.session.send_key(key_input, self.option_as_alt(cx));
    }

    fn handle_mouse_down(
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

        if event.button == GpuiMouseButton::Right {
            if PaneController::should_report_mouse(frame.modes, event.modifiers.shift)
                && self.send_live_mouse_event(
                    MouseAction::Press,
                    Some(MouseButton::Right),
                    event.position,
                    event.modifiers,
                    &frame,
                )
            {
                return;
            }

            let hovered_block = self
                .render_state
                .borrow()
                .hit_map
                .hovered_block(event.position)
                .and_then(|c| c.block_id);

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

        if event.button == GpuiMouseButton::Middle {
            if PaneController::should_report_mouse(frame.modes, event.modifiers.shift) {
                let _ = self.send_live_mouse_event(
                    MouseAction::Press,
                    Some(MouseButton::Middle),
                    event.position,
                    event.modifiers,
                    &frame,
                );
            }

            return;
        }

        if event.button != GpuiMouseButton::Left {
            return;
        }

        // Cmd/Ctrl + Click opens hovered link (resolving uncached file paths / frozen blocks off-thread).
        if nmd_ui::is_primary_modifier(event.modifiers, cx.platform_info().os)
            && self.open_link_at_click(event.position, &frame, cx)
        {
            return;
        }

        if PaneController::should_report_mouse(frame.modes, event.modifiers.shift)
            && self.send_live_mouse_event(
                MouseAction::Press,
                Some(MouseButton::Left),
                event.position,
                event.modifiers,
                &frame,
            )
        {
            return;
        }

        if !dismissed_menu && event.click_count == 1 && !event.modifiers.alt {
            let clicked_block = self
                .render_state
                .borrow()
                .hit_map
                .hovered_block(event.position)
                .and_then(|c| c.block_id);

            self.pending_block_click = Some(clicked_block);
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

                let blocks = self.session.block_snapshot();

                let is_block_list = resolve_viewport_mode(
                    frame.alt_screen,
                    self.config.command_blocks,
                    blocks.entries().len(),
                ) == ViewportMode::BlockList;

                let frozen_lines: usize = blocks.entries().iter().map(|entry| entry.rows).sum();

                let needs_async = selection_expand_needs_async(
                    &frame,
                    frozen_lines,
                    is_block_list,
                    hit.point,
                    mode,
                    ASYNC_COPY_ROW_THRESHOLD,
                );

                if needs_async {
                    self.controller
                        .start_pending_expanded_selection(hit.point, mode);

                    self.spawn_async_selection_expand(
                        Arc::clone(&frame),
                        blocks,
                        is_block_list,
                        hit.point,
                        mode,
                        false,
                        cx,
                    );
                } else {
                    self.selection_expand_seq = self.selection_expand_seq.wrapping_add(1);

                    // Reuse the checked `frame` and `frozen_lines` snapshot without a `BlockReader`
                    // so the synchronous UI path can never acquire or drop a native `BlockRef`.
                    if is_block_list {
                        let surface = LiveBlockSurface::new(&frame, frozen_lines);

                        self.controller.start_selection(
                            &surface,
                            hit.point,
                            event.click_count,
                            event.modifiers.alt,
                        );
                    } else {
                        self.controller.start_selection(
                            frame.as_ref(),
                            hit.point,
                            event.click_count,
                            event.modifiers.alt,
                        );
                    }
                }
            }

            if self.controller.selection != prev_selection {
                cx.notify();
            }
        }
    }

    fn handle_mouse_move(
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
                    let blocks = self.session.block_snapshot();

                    let is_block_list = resolve_viewport_mode(
                        frame.alt_screen,
                        self.config.command_blocks,
                        blocks.entries().len(),
                    ) == ViewportMode::BlockList;

                    let frozen_lines: usize = blocks.entries().iter().map(|entry| entry.rows).sum();

                    let needs_async = selection_expand_needs_async(
                        &frame,
                        frozen_lines,
                        is_block_list,
                        hit.point,
                        mode,
                        ASYNC_COPY_ROW_THRESHOLD,
                    );

                    if needs_async {
                        self.controller.drag.last_point = Some(hit.point);

                        self.spawn_async_selection_expand(
                            Arc::clone(&frame),
                            blocks,
                            is_block_list,
                            hit.point,
                            mode,
                            true,
                            cx,
                        );
                    } else {
                        self.selection_expand_seq = self.selection_expand_seq.wrapping_add(1);

                        if is_block_list {
                            let surface = LiveBlockSurface::new(&frame, frozen_lines);

                            self.controller.update_selection_drag(&surface, hit.point);
                        } else {
                            self.controller
                                .update_selection_drag(frame.as_ref(), hit.point);
                        }
                    }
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
                match self.controller.drag_auto_scroll(
                    f32::from(event.position.y),
                    f32::from(bounds.top()),
                    f32::from(bounds.bottom()),
                ) {
                    AutoScrollDir::Up(lines) => {
                        if mode == ViewportMode::BlockList {
                            self.list_state.scroll_by(px(-lines * cell_height_px));
                        } else {
                            self.session.scroll_delta(lines.round() as isize);
                        }

                        scrolled = true;
                    }
                    AutoScrollDir::Down(lines) => {
                        if mode == ViewportMode::BlockList {
                            self.list_state.scroll_by(px(lines * cell_height_px));
                        } else {
                            self.session.scroll_delta(-(lines.round() as isize));
                        }

                        scrolled = true;
                    }
                    AutoScrollDir::None => {}
                }
            }

            if self.controller.selection != prev_selection || scrolled {
                cx.notify();
            }

            return;
        }

        if PaneController::should_report_mouse(frame.modes, event.modifiers.shift) {
            let button = event.pressed_button.and_then(gpui_button_to_terminal);

            if button.is_some() || frame.modes.contains(TerminalModes::MOUSE_MOTION) {
                let _ = self.send_live_mouse_event(
                    MouseAction::Motion,
                    button,
                    event.position,
                    event.modifiers,
                    &frame,
                );
            }
        }

        let mut changed = false;

        if nmd_ui::is_primary_modifier(event.modifiers, cx.platform_info().os) {
            let hit = self
                .render_state
                .borrow()
                .hit_map
                .hit_test(event.position, false);

            let probe = hit.map(|h| (h.point, h.block_id, frame.revision));

            if probe != self.controller.last_link_probe {
                self.controller.last_link_probe = probe;

                // Short-circuit when sweeping across columns already covered by the resolved link
                // on an immutable frozen block (or same live frame revision).
                let stays_on_resolved_link = hit.is_some_and(|h| {
                    self.controller.hovered_link.as_ref().is_some_and(|link| {
                        link.segments.iter().any(|&(line, col, cols)| {
                            line == h.point.line
                                && h.point.col >= col
                                && h.point.col < col.saturating_add(cols)
                        })
                    })
                });

                if !stays_on_resolved_link {
                    if let Some(hit) = hit {
                        if self.probe_link_for_hover(hit, &frame, cx) {
                            changed = true;
                        }
                    } else {
                        self.link_probe_seq = self.link_probe_seq.wrapping_add(1);
                        self.link_probe_task = None;

                        if self.controller.hovered_link.take().is_some() {
                            changed = true;
                        }
                    }
                }
            }
        } else {
            self.controller.last_link_probe = None;
            self.link_probe_seq = self.link_probe_seq.wrapping_add(1);
            self.link_probe_task = None;

            if self.controller.hovered_link.take().is_some() {
                changed = true;
            }
        }

        if changed {
            cx.notify();
        }
    }

    fn handle_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let frame = self.session.latest_frame();

        if PaneController::should_report_mouse(frame.modes, event.modifiers.shift)
            && let Some(button) = gpui_button_to_terminal(event.button)
        {
            let _ = self.send_live_mouse_event(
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
            let up_block = self
                .render_state
                .borrow()
                .hit_map
                .hovered_block(event.position)
                .and_then(|c| c.block_id);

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

    fn send_live_mouse_event(
        &self,
        action: MouseAction,
        button: Option<MouseButton>,
        position: Point<Pixels>,
        modifiers: Modifiers,
        frame: &PublishedFrame,
    ) -> bool {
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

    fn hovered_link_covers_hit(&self, hit: HitTestResult) -> Option<HoveredLink> {
        let link = self.controller.hovered_link.as_ref()?;

        let covers = link.segments.iter().any(|&(line, col, cols)| {
            line == hit.point.line
                && hit.point.col >= col
                && hit.point.col < col.saturating_add(cols)
        });

        covers.then(|| link.clone())
    }

    fn lookup_cached_link_path(
        &mut self,
        raw_path: &str,
        workspace_root: Option<&PathBuf>,
    ) -> Option<Option<PathBuf>> {
        let key = (raw_path.to_string(), workspace_root.cloned());

        if let Some((stored_at, resolved)) = self.link_path_cache.get(&key) {
            if stored_at.elapsed() <= LINK_PATH_CACHE_TTL {
                return Some(resolved.clone());
            }

            self.link_path_cache.remove(&key);
        }

        None
    }

    fn insert_cached_link_path(
        &mut self,
        raw_path: String,
        workspace_root: Option<PathBuf>,
        resolved: Option<PathBuf>,
    ) {
        if self.link_path_cache.len() >= LINK_PATH_CACHE_CAPACITY {
            let now = Instant::now();

            self.link_path_cache.retain(|_, (stored_at, _)| {
                now.saturating_duration_since(*stored_at) <= LINK_PATH_CACHE_TTL
            });

            if self.link_path_cache.len() >= LINK_PATH_CACHE_CAPACITY {
                self.link_path_cache.clear();
            }
        }

        self.link_path_cache
            .insert((raw_path, workspace_root), (Instant::now(), resolved));
    }

    fn parse_live_link_candidate(
        hit: HitTestResult,
        frame: &PublishedFrame,
    ) -> Option<LinkCandidate> {
        let base_row = hit.local_row as i64;
        let row_count = frame.live_block_row_count() as i64;

        parse_link_candidate(hit.point.col as usize, |delta| {
            let target = base_row + delta;

            if target < 0 || target >= row_count {
                return None;
            }

            let snap = frame.live_block_row(target as usize)?;

            Some(RowLinkInput {
                text: snap.plain_text(frame.cols),
                wrapped: snap.meta.wrapped,
                hyperlinks: snap.meta.hyperlinks.clone(),
            })
        })
    }

    fn map_link_segments(anchor_line: usize, segments: Vec<RowSegment>) -> Vec<(usize, u16, u16)> {
        segments
            .into_iter()
            .filter_map(|seg| {
                let line = anchor_line.checked_add_signed(seg.delta as isize)?;

                Some((line, seg.col as u16, seg.cols as u16))
            })
            .collect()
    }

    fn resolve_frozen_link_blocking(
        hit: HitTestResult,
        block_id: u64,
        blocks: &nmd_terminal::BlockSnapshot,
        reader: &nmd_terminal::BlockReader,
        workspace_root: Option<&Path>,
    ) -> Option<HoveredLink> {
        const LINK_WRAP_WINDOW: i64 = 8;

        let window_rows: [Option<RowLinkInput>; 17] = {
            let palette = reader.palette();
            let entry = blocks.find_by_id(block_id)?;
            let block_ref = reader.acquire(entry.handle)?;
            let cols = block_ref.cols();
            let base_row = hit.local_row as i64;
            let row_count = entry.rows as i64;

            array::from_fn(|slot| {
                let delta = slot as i64 - LINK_WRAP_WINDOW;
                let target = base_row + delta;

                if target < 0 || target >= row_count {
                    return None;
                }

                let snap = block_ref
                    .read_row(target as usize, &palette)
                    .ok()
                    .flatten()?;

                Some(RowLinkInput {
                    text: snap.plain_text(cols),
                    wrapped: snap.meta.wrapped,
                    hyperlinks: snap.meta.hyperlinks,
                })
            })
        };

        let resolved = resolve_link(hit.point.col as usize, workspace_root, |delta| {
            let slot = usize::try_from(delta + LINK_WRAP_WINDOW).ok()?;

            window_rows.get(slot)?.clone()
        })?;

        Some(HoveredLink {
            target: resolved.target,
            segments: Self::map_link_segments(hit.point.line, resolved.segments),
        })
    }

    /// Resolves live OSC-8 / URLs and TTL-cached paths synchronously (zero I/O), and offloads
    /// uncached filesystem path probes and frozen-block `BlockReader` reads to `background_executor`.
    fn probe_link_for_hover(
        &mut self,
        hit: HitTestResult,
        frame: &PublishedFrame,
        cx: &mut Context<Self>,
    ) -> bool {
        self.link_probe_seq = self.link_probe_seq.wrapping_add(1);
        self.link_probe_task = None;

        let seq = self.link_probe_seq;
        let workspace_root = self.config.workspace_root.clone();

        if let Some(block_id) = hit.block_id {
            let blocks = self.session.block_snapshot();
            let reader = self.session.block_reader().clone();

            self.link_probe_task = Some(cx.spawn(async move |weak, cx| {
                let next_link = cx
                    .background_executor()
                    .spawn(async move {
                        Self::resolve_frozen_link_blocking(
                            hit,
                            block_id,
                            &blocks,
                            &reader,
                            workspace_root.as_deref(),
                        )
                    })
                    .await;

                let _ = weak.update(cx, |this, cx| {
                    if this.link_probe_seq != seq {
                        return;
                    }

                    this.link_probe_task = None;

                    if this.controller.hovered_link != next_link {
                        this.controller.hovered_link = next_link;

                        cx.notify();
                    }
                });
            }));

            return false;
        }

        let next_link = match Self::parse_live_link_candidate(hit, frame) {
            None => None,
            Some(LinkCandidate::Url(resolved)) => Some(HoveredLink {
                target: resolved.target,
                segments: Self::map_link_segments(hit.point.line, resolved.segments),
            }),
            Some(LinkCandidate::FilePath {
                raw_path,
                line,
                column,
                segments,
            }) => {
                if let Some(cached) =
                    self.lookup_cached_link_path(&raw_path, workspace_root.as_ref())
                {
                    cached.map(|path| HoveredLink {
                        target: LinkTarget::WorkspaceFile { path, line, column },
                        segments: Self::map_link_segments(hit.point.line, segments),
                    })
                } else {
                    let mapped_segments = Self::map_link_segments(hit.point.line, segments);
                    let raw_for_cache = raw_path.clone();
                    let root_for_cache = workspace_root.clone();

                    self.link_probe_task = Some(cx.spawn(async move |weak, cx| {
                        let resolved = cx
                            .background_executor()
                            .spawn(async move {
                                resolve_existing_file(&raw_path, workspace_root.as_deref())
                            })
                            .await;

                        let _ = weak.update(cx, |this, cx| {
                            this.insert_cached_link_path(
                                raw_for_cache,
                                root_for_cache,
                                resolved.clone(),
                            );

                            if this.link_probe_seq != seq {
                                return;
                            }

                            this.link_probe_task = None;

                            let next_link = resolved.map(|path| HoveredLink {
                                target: LinkTarget::WorkspaceFile { path, line, column },
                                segments: mapped_segments,
                            });

                            if this.controller.hovered_link != next_link {
                                this.controller.hovered_link = next_link;

                                cx.notify();
                            }
                        });
                    }));

                    return false;
                }
            }
        };

        if self.controller.hovered_link != next_link {
            self.controller.hovered_link = next_link;

            true
        } else {
            false
        }
    }

    /// Handles Cmd/Ctrl+Click without blocking the UI thread on filesystem stats or frozen reads.
    /// Returns `true` if a link was opened immediately or an async probe was dispatched.
    fn open_link_at_click(
        &mut self,
        position: Point<Pixels>,
        frame: &PublishedFrame,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(hit) = self.render_state.borrow().hit_map.hit_test(position, false) else {
            return false;
        };

        if let Some(link) = self.hovered_link_covers_hit(hit) {
            cx.emit(TerminalPaneEvent::OpenLink(link.target));

            return true;
        }

        let workspace_root = self.config.workspace_root.clone();

        if let Some(block_id) = hit.block_id {
            let blocks = self.session.block_snapshot();
            let reader = self.session.block_reader().clone();

            cx.spawn(async move |weak, cx| {
                let resolved = cx
                    .background_executor()
                    .spawn(async move {
                        Self::resolve_frozen_link_blocking(
                            hit,
                            block_id,
                            &blocks,
                            &reader,
                            workspace_root.as_deref(),
                        )
                    })
                    .await;

                if let Some(link) = resolved {
                    let _ = weak.update(cx, |_this, cx| {
                        cx.emit(TerminalPaneEvent::OpenLink(link.target));
                    });
                }
            })
            .detach();

            return true;
        }

        match Self::parse_live_link_candidate(hit, frame) {
            None => false,
            Some(LinkCandidate::Url(resolved)) => {
                cx.emit(TerminalPaneEvent::OpenLink(resolved.target));

                true
            }
            Some(LinkCandidate::FilePath {
                raw_path,
                line,
                column,
                ..
            }) => {
                if let Some(cached) =
                    self.lookup_cached_link_path(&raw_path, workspace_root.as_ref())
                {
                    if let Some(path) = cached {
                        cx.emit(TerminalPaneEvent::OpenLink(LinkTarget::WorkspaceFile {
                            path,
                            line,
                            column,
                        }));

                        return true;
                    }

                    return false;
                }

                let raw_for_cache = raw_path.clone();
                let root_for_cache = workspace_root.clone();

                cx.spawn(async move |weak, cx| {
                    let resolved = cx
                        .background_executor()
                        .spawn(async move {
                            resolve_existing_file(&raw_path, workspace_root.as_deref())
                        })
                        .await;

                    let _ = weak.update(cx, |this, cx| {
                        this.insert_cached_link_path(
                            raw_for_cache,
                            root_for_cache,
                            resolved.clone(),
                        );

                        if let Some(path) = resolved {
                            cx.emit(TerminalPaneEvent::OpenLink(LinkTarget::WorkspaceFile {
                                path,
                                line,
                                column,
                            }));
                        }
                    });
                })
                .detach();

                true
            }
        }
    }

    fn handle_drop_paths(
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

        let payload = escaped.join(" ");

        let scrolled = self.scroll_to_bottom_if_needed();

        window.focus(&self.focus_handle, cx);
        self.session.paste_text(payload, false, true);

        if scrolled {
            cx.notify();
        }
    }

    fn send_tab_key(&mut self, shift: bool, cx: &mut Context<Self>) {
        let mods = if shift {
            TerminalModifiers::SHIFT
        } else {
            TerminalModifiers::empty()
        };

        let had_selection = self.controller.selection.is_some();
        let scrolled = self.scroll_to_bottom_if_needed();

        self.controller.clear_selection();

        self.session.send_key(
            KeyInput {
                key: TerminalKey::Tab,
                action: KeyAction::Press,
                modifiers: mods,
                consumed_modifiers: TerminalModifiers::empty(),
                text: None,
                unshifted_codepoint: Some('\t'),
                composing: false,
            },
            self.option_as_alt(cx),
        );

        if had_selection || scrolled {
            cx.notify();
        }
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

        let had_selection = self.controller.selection.is_some();
        let scrolled = self.scroll_to_bottom_if_needed();

        self.controller.clear_selection();
        self.session.send_input(new_text.as_bytes().to_vec());

        if had_selection || scrolled {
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

            let mode = resolve_viewport_mode(
                frame.alt_screen,
                self.config.command_blocks,
                blocks.entries().len(),
            );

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

        let base_run = base_text_run(&self.config, &self.theme);

        let paint_input = Rc::new(TerminalPaintInput {
            pane: cx.entity(),
            focus_handle: self.focus_handle.clone(),
            session: self.session.clone(),
            frame: Arc::clone(&frame),
            config: self.config.clone(),
            theme: self.theme.clone(),
            base_run,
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
            .on_action(cx.listener(|this, _: &Paste, _, cx| {
                this.paste_from_clipboard(cx);
            }))
            .on_action(cx.listener(|this, _: &Clear, _, cx| {
                this.clear_terminal(cx);
            }))
            .on_action(cx.listener(|this, _: &Find, window, cx| {
                this.open_find(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectAll, _, cx| {
                this.select_all(cx);
            }))
            .on_action(cx.listener(|this, _: &PrevBlock, _, cx| {
                this.jump_prev_block(cx);
            }))
            .on_action(cx.listener(|this, _: &NextBlock, _, cx| {
                this.jump_next_block(cx);
            }))
            .on_action(cx.listener(|_, _: &ZoomIn, _, cx| {
                cx.emit(TerminalPaneEvent::ZoomIn);
            }))
            .on_action(cx.listener(|_, _: &ZoomOut, _, cx| {
                cx.emit(TerminalPaneEvent::ZoomOut);
            }))
            .on_action(cx.listener(|_, _: &ZoomReset, _, cx| {
                cx.emit(TerminalPaneEvent::ZoomReset);
            }))
            .on_action(cx.listener(|this, _: &SendTab, _, cx| {
                this.send_tab_key(false, cx);
            }))
            .on_action(cx.listener(|this, _: &SendShiftTab, _, cx| {
                this.send_tab_key(true, cx);
            }))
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

                let chrome = state
                    .hit_map
                    .chrome
                    .iter()
                    .find(|c| c.block_id == Some(active_id))
                    .cloned();

                chrome.map(|c| (c, pane_top))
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
            ViewportMode::BlockList => Scrollbar::for_list(self.list_state.clone())
                .id(("terminal-scrollbar", cx.entity_id()))
                .thumb_colors(
                    self.theme.scrollbar_thumb,
                    self.theme.scrollbar_thumb_hover,
                    self.theme.scrollbar_thumb_hover,
                )
                .auto_hide(Scrollbar::DEFAULT_AUTO_HIDE_DELAY),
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
                .following_tail(following_tail)
                .id(("terminal-scrollbar", cx.entity_id()))
                .thumb_colors(
                    self.theme.scrollbar_thumb,
                    self.theme.scrollbar_thumb_hover,
                    self.theme.scrollbar_thumb_hover,
                )
                .auto_hide(Scrollbar::DEFAULT_AUTO_HIDE_DELAY);

                if let Some(bounds) = pane_bounds {
                    bar = bar.scroll_viewport_bounds(bounds);
                }

                bar
            }
        };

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

fn alignment_for_prompt(position: TerminalPromptPosition) -> ListAlignment {
    match position {
        TerminalPromptPosition::Top => ListAlignment::Top,
        TerminalPromptPosition::Bottom => ListAlignment::Bottom,
    }
}

fn gpui_modifiers_to_terminal(mods: Modifiers) -> TerminalModifiers {
    let mut out = TerminalModifiers::empty();

    if mods.shift {
        out.insert(TerminalModifiers::SHIFT);
    }

    if mods.control {
        out.insert(TerminalModifiers::CTRL);
    }

    if mods.alt {
        out.insert(TerminalModifiers::ALT);
    }

    if mods.platform {
        out.insert(TerminalModifiers::SUPER);
    }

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

    (chars.next().is_none()).then_some(ch)
}
