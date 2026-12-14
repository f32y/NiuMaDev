use std::array;
use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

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
    AutoScrollDir, BlockEntry, KeyAction, KeyGuardDecision, KeyInput, LinkTarget, MouseAction,
    MouseButton, MouseEventInput, OptionAsAlt, PaneController, ProgressReport, PublishedFrame,
    RowLinkInput, SearchMatch, SearchMatchLocation, TargetPlatform, TerminalEvent,
    TerminalEventReceiver, TerminalKey, TerminalModes, TerminalModifiers, TerminalSession,
    UnifiedSurface, WakeHook, WakeReceiver, WakeSignal, WheelOutcome, escape_path_for_shell,
    extract_selected_text, format_shell_command_for_input, resolve_link, wake_channel,
};
use nmd_ui::{ActiveTheme, Scrollbar, TextInputEvent, TextInputView};
use rustc_hash::FxHashSet;

use crate::block_list::{BlockListMirror, ListOp};
use crate::config::{TerminalActionLabels, TerminalConfig, TerminalTheme};
use crate::elements::{
    BlockCatalogSnapshot, BlockListElement, TerminalGridElement, TerminalPaintInput,
    TerminalRenderState, base_text_run, live_rows_for_block_list,
};
use crate::graphics::{GenerationStore, ImageReleases, ReleaseQueue};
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
                this.refresh_find_results();

                cx.notify();
            }
            TextInputEvent::Submit(_) => {
                this.find_next(cx);
            }
            TextInputEvent::Escape => {
                this.controller.close_find();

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
            _tasks: tasks,
            _subscriptions: subscriptions,
        }
    }

    pub fn config(&self) -> &TerminalConfig {
        &self.config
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

    /// Inserts a command string into the terminal without pressing Enter,
    /// using bracketed paste when supported or safe single-line folding otherwise.
    pub fn paste_command_without_executing(&self, command: &str) {
        let bracketed = self
            .session
            .modes()
            .contains(TerminalModes::BRACKETED_PASTE);

        let formatted = format_shell_command_for_input(command, bracketed);

        if !formatted.is_empty() {
            self.session.send_input(formatted);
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

    /// Copies the active selection (or the visible screen plain text if nothing is selected).
    pub fn copy_selection_or_screen(&mut self, cx: &mut Context<Self>) -> bool {
        let text = self.extract_selected_text().unwrap_or_else(|| {
            let frame = self.session.latest_frame();

            frame.plain_text()
        });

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

        self.pending_block_click = None;

        {
            let mut state = self.render_state.borrow_mut();

            state.frozen_images.clear();
            state.frozen_rows.clear();
            state.live_scrollback_rows.clear();

            state.last_live_scrollback_request = None;
        }

        self.session.clear();
        self.list_state.scroll_to_end();

        cx.emit(TerminalPaneEvent::ClearRequested);
        cx.notify();
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        let frame = self.session.latest_frame();

        with_selection_surface!(self, &frame, |surface| {
            self.controller.select_all(surface);
        });

        cx.notify();
    }

    pub fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.controller.open_find();
        self.refresh_find_results();

        let input_focus = self.find_input.read(cx).focus_handle(cx);

        window.focus(&input_focus, cx);

        self.find_input.update(cx, |input, cx| {
            input.select_all_text(window, cx);
        });

        cx.notify();
    }

    pub fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.controller.close_find();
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
            self.refresh_find_results();
        }

        cx.notify();
    }

    pub(crate) fn toggle_find_case(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.controller.toggle_find_case();
        self.refresh_find_results();

        cx.notify();
    }

    pub(crate) fn find_next(&mut self, cx: &mut Context<Self>) {
        let refreshed = if self.controller.find.dirty {
            self.refresh_find_results();

            true
        } else {
            false
        };

        if let Some(matched) = self.controller.find_next() {
            self.reveal_search_match(matched);

            cx.notify();
        } else if refreshed {
            cx.notify();
        }
    }

    pub(crate) fn find_prev(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let refreshed = if self.controller.find.dirty {
            self.refresh_find_results();

            true
        } else {
            false
        };

        if let Some(matched) = self.controller.find_prev() {
            self.reveal_search_match(matched);

            cx.notify();
        } else if refreshed {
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
                if let Some(output) = self.read_block_plain_text(&entry) {
                    cx.write_to_clipboard(ClipboardItem::new_string(output));
                }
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
                let output = self.read_block_plain_text(&entry).unwrap_or_default();

                cx.emit(TerminalPaneEvent::CustomBlockAction {
                    action_id,
                    command: entry.meta.command,
                    cwd: entry.meta.cwd.or_else(|| self.last_cwd.clone()),
                    exit_code: entry.meta.exit_code,
                    output,
                });
            }
        }
    }

    pub(crate) fn trigger_custom_action_from_selection(
        &mut self,
        action_id: SharedString,
        cx: &mut Context<Self>,
    ) {
        let Some(output) = self.extract_selected_text() else {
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
                }

                if self.controller.find.open && !self.controller.find.query.is_empty() {
                    self.controller.mark_find_dirty();
                }

                self.notify_if_visible(cx);
            }
            TerminalEvent::ImageDelta(delta) => {
                self.generations.borrow_mut().apply_delta(&delta);

                self.notify_if_visible(cx);
            }
            TerminalEvent::Exited(code) => {
                cx.emit(TerminalPaneEvent::Exited(code));
            }
        }
    }

    fn read_block_plain_text(&self, entry: &BlockEntry) -> Option<String> {
        let block_ref = self.session.block_reader().acquire(entry.handle)?;

        block_ref.format_plain().ok()
    }

    fn refresh_find_results(&mut self) {
        let frame = self.session.latest_frame();
        let blocks = self.session.block_snapshot();
        let reader = self.session.block_reader();

        self.controller.refresh_find(&blocks, reader, &frame);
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

        // Cmd/Ctrl + Click opens hovered link.
        if nmd_ui::is_primary_modifier(event.modifiers, cx.platform_info().os)
            && let Some(link) = self.resolve_link_at_point(event.position, &frame)
        {
            cx.emit(TerminalPaneEvent::OpenLink(link.target));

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

            with_selection_surface!(self, &frame, |surface| {
                self.controller.start_selection(
                    surface,
                    hit.point,
                    event.click_count,
                    event.modifiers.alt,
                );
            });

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
                    nmd_terminal::SelectionMode::Char | nmd_terminal::SelectionMode::Block
                ) {
                    self.controller.update_simple_selection_drag(hit.point);
                } else {
                    with_selection_surface!(self, &frame, |surface| {
                        self.controller.update_selection_drag(surface, hit.point);
                    });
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
                    let next_link = hit.and_then(|h| self.resolve_link_at_hit(h, &frame));

                    if self.controller.hovered_link != next_link {
                        self.controller.hovered_link = next_link;
                        changed = true;
                    }
                }
            }
        } else {
            self.controller.last_link_probe = None;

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

    fn resolve_link_at_point(
        &self,
        position: Point<Pixels>,
        frame: &PublishedFrame,
    ) -> Option<HoveredLink> {
        let hit = self
            .render_state
            .borrow()
            .hit_map
            .hit_test(position, false)?;

        self.resolve_link_at_hit(hit, frame)
    }

    fn resolve_link_at_hit(
        &self,
        hit: HitTestResult,
        frame: &PublishedFrame,
    ) -> Option<HoveredLink> {
        const LINK_WRAP_WINDOW: i64 = 8;

        let workspace_root = self.config.workspace_root.as_deref();

        let resolved = if let Some(block_id) = hit.block_id {
            // Snapshot only the small wrapped-line window from the frozen block and release
            // `BlockRef` BEFORE running filesystem `is_file()` probes.
            let window_rows: [Option<RowLinkInput>; 17] = {
                let blocks = self.session.block_snapshot();
                let reader = self.session.block_reader();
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

            resolve_link(hit.point.col as usize, workspace_root, |delta| {
                let slot = usize::try_from(delta + LINK_WRAP_WINDOW).ok()?;

                window_rows.get(slot)?.clone()
            })?
        } else {
            let base_row = hit.local_row as i64;
            let row_count = frame.live_block_row_count() as i64;

            resolve_link(hit.point.col as usize, workspace_root, |delta| {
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
            })?
        };

        let anchor_line = hit.point.line;

        let segments = resolved
            .segments
            .into_iter()
            .filter_map(|seg| {
                let line = anchor_line.checked_add_signed(seg.delta as isize)?;

                Some((line, seg.col as u16, seg.cols as u16))
            })
            .collect();

        Some(HoveredLink {
            target: resolved.target,
            segments,
        })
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

        let (mode, catalog, live_rows, has_active_command, active_block_has_command, list_ops) = {
            let blocks = self.session.block_snapshot();

            if self.controller.find.dirty {
                let reader = self.session.block_reader();

                self.controller.refresh_find(&blocks, reader, &frame);
            }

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
