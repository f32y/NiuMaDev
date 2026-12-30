mod input;
mod links;
mod render;
mod search;
mod selection;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use gpui::{
    App, AppContext, Bounds, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable,
    FollowMode, ListAlignment, ListOffset, ListState, Pixels, Point, SharedString, Subscription,
    Task, Window, px,
};
use nmd_terminal::{
    BlockEntry, BlockHandle, BlockListMirror, BlockSnapshot, ImageDelta, LinkTarget,
    PaneController, ProgressReport, PublishedFrame, SearchMatch, TerminalEvent,
    TerminalEventReceiver, TerminalSession, WakeHook, WakeReceiver, WakeSignal, wake_channel,
};
use nmd_ui::{TextInputEvent, TextInputView};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::config::{TerminalActionLabels, TerminalConfig, TerminalTheme};
use crate::elements::{BlockCatalogSnapshot, TerminalRenderState};
use crate::graphics::{GenerationStore, ImageReleases, ReleaseQueue, decode_delta_added};
use crate::overlays::BlockPillAction;
use crate::pane::links::LinkProbeState;
use crate::pane::render::alignment_for_prompt;
use crate::pane::search::FindWorkerState;
use crate::viewport::{HitTestResult, ViewportMode, resolve_viewport_mode};

const HIDDEN_CACHE_RELEASE_GRACE: Duration = Duration::from_secs(30);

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

/// UI-side terminal memory caches split between live history rendering and frozen block caches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TerminalPaneMemoryStats {
    pub history_ui_bytes: usize,
    pub block_ui_bytes: usize,
}

struct TerminalContextMenuState {
    position: Point<Pixels>,
    block_id: Option<u64>,
    block_has_command: bool,
    transition_key: u64,
}

#[derive(Default)]
struct KittyDeltaState {
    seq: u64,
    latest_seq: FxHashMap<u32, u64>,
    inflight_decodes: usize,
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
    hidden_cache_release_task: Option<Task<()>>,
    focused: bool,
    wake_signal: Option<WakeSignal>,
    kitty_deltas: KittyDeltaState,
    find_worker: FindWorkerState,
    link_probe: LinkProbeState,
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

        let subscriptions = vec![cx.subscribe(&find_input, |this, _, event, cx| match event {
            TextInputEvent::Changed(value) => {
                this.controller.set_find_query(value.to_string());
                this.schedule_find_refresh(false, cx);
                cx.notify();
            }
            TextInputEvent::Submit(_) => this.find_next(cx),
            TextInputEvent::Escape => {
                this.close_find_state();
                cx.notify();
            }
        })];

        let mut tasks = vec![cx.spawn(async move |weak, cx| {
            while let Some(first) = events.recv().await {
                let mut batch = vec![first];

                while let Some(next) = events.try_recv() {
                    batch.push(next);
                }

                if weak
                    .update(cx, |this, cx| {
                        for event in batch {
                            this.handle_terminal_event(event, cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })];

        let wake_signal = wake.as_ref().map(|(signal, _)| signal.clone());

        if let Some((_, mut wake_rx)) = wake {
            tasks.push(cx.spawn(async move |weak, cx| {
                while wake_rx.next().await.is_some() {
                    if weak
                        .update(cx, |this, cx| {
                            this.mark_find_dirty_if_active();
                            this.notify_if_visible(cx);
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }));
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
            hidden_cache_release_task: None,
            focused: false,
            wake_signal,
            kitty_deltas: KittyDeltaState::default(),
            find_worker: FindWorkerState::default(),
            link_probe: LinkProbeState::default(),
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
        self.find_input
            .update(cx, |input, cx| input.set_placeholder(placeholder, cx));
        self.labels = labels;
        self.notify_if_visible(cx);
    }

    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.visible == visible {
            return;
        }

        self.visible = visible;
        self.session.set_visible(visible);

        if visible {
            self.hidden_cache_release_task = None;

            if self.dirty_while_hidden {
                self.dirty_while_hidden = false;
                cx.notify();
            }
        } else if self.render_state.borrow().has_releasable_caches() {
            self.hidden_cache_release_task = Some(cx.spawn(async move |weak, cx| {
                cx.background_executor()
                    .timer(HIDDEN_CACHE_RELEASE_GRACE)
                    .await;

                let _ = weak.update(cx, |this, _cx| {
                    if !this.visible {
                        this.render_state.borrow_mut().release_hidden_caches();
                        this.hidden_cache_release_task = None;
                    }
                });
            }));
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

    fn viewport_mode(&self, frame: &PublishedFrame, blocks: &BlockSnapshot) -> ViewportMode {
        resolve_viewport_mode(
            frame.alt_screen,
            self.config.command_blocks,
            blocks.entries().len(),
        )
    }

    fn is_block_list(&self, frame: &PublishedFrame, blocks: &BlockSnapshot) -> bool {
        self.viewport_mode(frame, blocks) == ViewportMode::BlockList
    }

    fn hit_test(&self, position: Point<Pixels>, clamp_vertical: bool) -> Option<HitTestResult> {
        self.render_state
            .borrow()
            .hit_map
            .hit_test(position, clamp_vertical)
    }

    fn hovered_block_id(&self, position: Point<Pixels>) -> Option<u64> {
        self.render_state
            .borrow()
            .hit_map
            .hovered_block_id(position)
    }

    fn block_has_command(blocks: &BlockSnapshot, block_id: u64) -> bool {
        blocks
            .find_by_id(block_id)
            .is_some_and(|entry| entry.meta.command.is_some())
    }

    fn reset_interaction_state(&mut self) {
        self.controller.clear_selection();
        self.controller.hovered_link = None;
        self.controller.last_link_probe = None;
        self.controller.active_block_id = None;
        self.pending_block_click = None;
    }

    pub fn clear_terminal(&mut self, cx: &mut Context<Self>) {
        self.reset_interaction_state();
        self.find_worker.reset_on_clear();
        self.link_probe.reset_on_clear();

        {
            let mut state = self.render_state.borrow_mut();
            state.shaped_cache.clear_and_release();
            state.frozen.clear_all();
            state.live_scrollback_rows.clear_and_release();
            state.last_live_scrollback_request = None;
        }

        self.kitty_deltas.seq = self.kitty_deltas.seq.wrapping_add(1);
        self.kitty_deltas.latest_seq.clear();
        self.session.clear();
        self.list_state.scroll_to_end();
        cx.emit(TerminalPaneEvent::ClearRequested);
        cx.notify();
    }

    pub fn jump_prev_block(&mut self, cx: &mut Context<Self>) {
        self.jump_block(false, cx);
    }

    pub fn jump_next_block(&mut self, cx: &mut Context<Self>) {
        self.jump_block(true, cx);
    }

    fn jump_block(&mut self, forward: bool, cx: &mut Context<Self>) {
        let count = self.session.block_snapshot().entries().len();

        if count == 0 {
            return;
        }

        let current_top = self.list_state.logical_scroll_top().item_ix;

        if forward && current_top + 1 >= count {
            self.list_state.scroll_to_end();
        } else {
            let item_ix = if forward {
                current_top + 1
            } else {
                current_top.saturating_sub(1).min(count - 1)
            };

            self.list_state.scroll_to(ListOffset {
                item_ix,
                offset_in_item: px(0.0),
            });
        }

        cx.notify();
    }

    pub(crate) fn handle_block_pill_action(
        &mut self,
        block_id: u64,
        action: BlockPillAction,
        cx: &mut Context<Self>,
    ) {
        let Some(entry): Option<BlockEntry> =
            self.session.block_snapshot().find_by_id(block_id).cloned()
        else {
            return;
        };

        match action {
            BlockPillAction::CopyCommand => {
                if let Some(cmd) = entry.meta.command {
                    cx.write_to_clipboard(ClipboardItem::new_string(cmd));
                }
            }
            BlockPillAction::CopyOutput => {
                self.with_block_plain_output(entry.handle, cx, |_, output, cx| {
                    if let Some(output) = output {
                        cx.write_to_clipboard(ClipboardItem::new_string(output));
                    }
                });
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
                let cwd = entry.meta.cwd.or_else(|| self.last_cwd.clone());
                let (command, exit_code) = (entry.meta.command, entry.meta.exit_code);

                self.with_block_plain_output(entry.handle, cx, move |_, output, cx| {
                    cx.emit(TerminalPaneEvent::CustomBlockAction {
                        action_id,
                        command,
                        cwd,
                        exit_code,
                        output: output.unwrap_or_default(),
                    });
                });
            }
        }
    }

    fn with_block_plain_output(
        &self,
        handle: BlockHandle,
        cx: &mut Context<Self>,
        on_output: impl FnOnce(&mut Self, Option<String>, &mut Context<Self>) + 'static,
    ) {
        let reader = self.session.block_reader().clone();

        cx.spawn(async move |weak, cx| {
            let output = cx
                .background_spawn(async move { reader.acquire(handle)?.format_plain().ok() })
                .await;
            let _ = weak.update(cx, |this, cx| on_output(this, output, cx));
        })
        .detach();
    }

    pub(crate) fn dismiss_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.context_menu.take().is_some() {
            cx.notify();
        }
    }

    fn handle_terminal_event(&mut self, event: TerminalEvent, cx: &mut Context<Self>) {
        match event {
            TerminalEvent::FrameReady if self.wake_signal.is_some() => {}
            TerminalEvent::FrameReady => {
                self.mark_find_dirty_if_active();
                self.notify_if_visible(cx);
            }
            TerminalEvent::TitleChanged(title) => cx.emit(TerminalPaneEvent::TitleChanged(title)),
            TerminalEvent::CwdChanged(cwd) => {
                self.last_cwd = Some(cwd.clone());
                cx.emit(TerminalPaneEvent::CwdChanged(cwd));
            }
            TerminalEvent::BusyChanged(busy) => cx.emit(TerminalPaneEvent::BusyChanged(busy)),
            TerminalEvent::Bell => cx.emit(TerminalPaneEvent::Bell),
            TerminalEvent::ClipboardWrite(_, text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
            TerminalEvent::DesktopNotification { title, body } => {
                cx.emit(TerminalPaneEvent::DesktopNotification { title, body });
            }
            TerminalEvent::ProgressReport(report) => {
                cx.emit(TerminalPaneEvent::ProgressReport(report));
            }
            TerminalEvent::AltScreenChanged(_) => {
                self.reset_interaction_state();
                self.notify_if_visible(cx);
            }
            TerminalEvent::PromptBoundaryTrusted(_) => {}
            TerminalEvent::PromptStarted
            | TerminalEvent::CommandStarted(_)
            | TerminalEvent::CommandFinished(_) => self.notify_if_visible(cx),
            TerminalEvent::BlocksChanged => self.handle_blocks_changed(cx),
            TerminalEvent::ImageDelta(delta) => self.handle_image_delta(delta, cx),
            TerminalEvent::Exited(code) => cx.emit(TerminalPaneEvent::Exited(code)),
        }
    }

    fn handle_blocks_changed(&mut self, cx: &mut Context<Self>) {
        self.controller.last_link_probe = None;
        let blocks = self.session.block_snapshot();

        if let Some(active_id) = self.controller.active_block_id
            && blocks.find_by_id(active_id).is_none()
        {
            self.controller.active_block_id = None;
        }

        {
            let mut state = self.render_state.borrow_mut();
            state.live_scrollback_rows.clear();
            state.last_live_scrollback_request = None;

            if state.frozen.has_cached_entries() {
                let live_ids: FxHashSet<u64> =
                    blocks.entries().iter().map(|e| e.handle.id()).collect();
                state.frozen.retain_blocks(&live_ids);
            }
        }

        self.mark_find_dirty_if_active();
        self.notify_if_visible(cx);
    }

    fn handle_image_delta(&mut self, delta: ImageDelta, cx: &mut Context<Self>) {
        self.kitty_deltas.seq = self.kitty_deltas.seq.wrapping_add(1);
        let seq = self.kitty_deltas.seq;

        for id in delta
            .added
            .iter()
            .map(|&(id, _)| id)
            .chain(delta.removed.iter().copied())
        {
            self.kitty_deltas.latest_seq.insert(id, seq);
        }

        if !delta.removed.is_empty() {
            self.generations.borrow_mut().remove_ids(&delta.removed);
        }

        if delta.added.is_empty() {
            self.prune_kitty_seq_if_idle();
            if !delta.removed.is_empty() {
                self.notify_if_visible(cx);
            }
            return;
        }

        self.kitty_deltas.inflight_decodes += 1;
        let added = delta.added;

        cx.spawn(async move |weak, cx| {
            let decoded = cx
                .background_spawn(async move { decode_delta_added(&added) })
                .await;

            let _ = weak.update(cx, |this, cx| {
                this.kitty_deltas.inflight_decodes =
                    this.kitty_deltas.inflight_decodes.saturating_sub(1);
                let mut inserted = false;

                {
                    let mut store = this.generations.borrow_mut();

                    for item in decoded {
                        if this.kitty_deltas.latest_seq.get(&item.id).copied() == Some(seq) {
                            store.insert_decoded(item);
                            inserted = true;
                        }
                    }
                }

                this.prune_kitty_seq_if_idle();

                if inserted {
                    this.notify_if_visible(cx);
                }
            });
        })
        .detach();
    }

    fn prune_kitty_seq_if_idle(&mut self) {
        if self.kitty_deltas.inflight_decodes == 0 && !self.generations.borrow().has_live_images() {
            self.kitty_deltas.latest_seq.clear();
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
                let sb = self.session.latest_frame().scrollbar;
                sb.offset < sb.total.saturating_sub(sb.len)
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

        if let Some(mut rx) = self.release_queue.borrow_mut().attach() {
            window
                .spawn(cx, async move |cx| {
                    while let Some(image) = rx.next().await {
                        let _ = cx.update(|window, _| {
                            let _ = window.drop_image(image);
                        });
                    }
                })
                .detach();
        }

        let focus_sub = cx.on_focus(&self.focus_handle, window, |this, _, cx| {
            if !this.focused {
                this.focused = true;
                this.session.send_focus(true);
                cx.notify();
            }
        });

        let blur_sub = cx.on_blur(&self.focus_handle, window, |this, _, cx| {
            this.handle_blur(cx);
        });
        self._subscriptions.extend([focus_sub, blur_sub]);
    }
}
