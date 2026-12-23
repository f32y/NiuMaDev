//! Virtualized conversation transcript pane backed by a single GPUI `ListState`.

mod callbacks;
mod disclosures;
mod find_controller;
mod patch_sync;
mod row_renderer;
mod selection_controller;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::mem::size_of;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    AnyWindowHandle, App, AppContext, Bounds, ClickEvent, Context, Div, Entity, EntityId,
    EventEmitter, FocusHandle, Focusable, FollowMode, InteractiveElement, IntoElement,
    KeyDownEvent, ListAlignment, ListOffset, ListState, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render, ScrollDelta, ScrollEvent,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Task, Window, canvas, div,
    list, px,
};
use nmd_base::id::{BackgroundTaskId, ChatId, SubagentId, TranscriptItemId};
use nmd_chat_core::{format_assistant_reply_preview, truncate_preview_text};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::{
    ChatPhase, ChatTurnMetrics, OutlineEntry, RewindCapabilities, TranscriptItem, UserMessageItem,
    ViewCursor, ViewSlots,
};
use nmd_protocol::state::{ChatWidthPreference, FrameRateLimit};
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, EdgeFadeMask, FloatingScrollPill, ListScrollbarView,
    PaneSlot, SCROLLBAR_TRACK_WIDTH, Scrollbar, Spinner, Theme,
};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use self::callbacks::ChatRowCallbacks;
use self::find_controller::ChatFindState;
use self::row_renderer::render_fork_banner;
use crate::background_task_card::BackgroundTaskOutputState;
use crate::diff_theme::DiffThemeColors;
use crate::grouper::{ForkBannerInfo, PreparedRow, TranscriptGrouper, WorkStep};
use crate::highlight::dispatch_highlight_requests;
use crate::html_frame::{HtmlDocumentLoader, release_owner_html_previews, sync_html_webview_theme};
use crate::image_cache::{
    ImageActionNotice, ImageByteLoader, ImageContextMenuRequest, ImageGalleryItem,
    ImageLightboxRequest, ImageSourceRef, default_image_save_dir, dispatch_image_requests,
    flush_pending_image_gpu_drops, load_gpui_image_for_clipboard, load_raw_image_bytes_for_export,
    resolve_local_image_gallery_item, spawn_copy_image_to_clipboard, spawn_save_image_with_prompt,
    suggested_image_filename,
};
use crate::markdown::TableColWidths;
use crate::math::{dispatch_math_requests, flush_pending_math_gpu_drops};
use crate::mermaid::{
    MermaidLightboxRequest, dispatch_mermaid_requests, flush_pending_mermaid_gpu_drops,
};
use crate::minimap::{
    ActiveTurnQuery, MINIMAP_MIN_TURNS, MINIMAP_OVERLAY_WIDTH_PX, MinimapPreviewCache,
    MinimapSyncState, MinimapTurn, MinimapView, resolve_active_turn_index,
};
use crate::selection::{DetectedTarget, SelectionRegistry, TranscriptSelection};
use crate::selection_menu::{
    ImageContextMenuCallbacks, ImageContextMenuState, LinkMenuCallbacks, LinkMenuState,
    SelectionMenuAction, render_image_context_menu, render_link_menu,
    render_selection_context_menu, render_selection_menu,
};
use crate::stream_fade::{STREAM_FADE_SETTLE_GRACE_MS, StreamFadeItemState, StreamFadeStateStore};

pub const HISTORY_PREFETCH_THRESHOLD_PX: f32 = 800.0;
const LIST_OVERDRAW_PX: f32 = 400.0;
const LIST_PADDING_TOP_PX: f32 = 12.0;
const LIST_PADDING_BOTTOM_PX: f32 = 20.0;
const LIST_VERTICAL_PADDING_PX: f32 = LIST_PADDING_TOP_PX + LIST_PADDING_BOTTOM_PX;
const SCROLL_TO_BOTTOM_THRESHOLD_PX: f32 = LIST_PADDING_BOTTOM_PX + 4.0;
const DRAG_SELECTION_THRESHOLD_PX: f32 = 3.0;
const AUTO_SCROLL_EDGE_PX: f32 = 28.0;
const AUTO_SCROLL_STEP_PX: f32 = 16.0;

#[derive(Clone, Debug)]
pub enum ChatViewEvent {
    CopyText(SharedString),
    QuoteSelection(SharedString),
    AskInSideChat(SharedString),
    SendToTerminal(SharedString),
    AddFileReference(SharedString),
    OpenUrl(SharedString),
    OpenFile(SharedString),
    RevealFile(SharedString),
    OpenImageLightbox(ImageLightboxRequest),
    OpenMermaidLightbox(MermaidLightboxRequest),
    ImageActionNotice(ImageActionNotice),
    OpenParentChat(ChatId),
    OpenSubagent {
        chat_id: ChatId,
        subagent_id: SubagentId,
    },
    StopSubagent {
        chat_id: ChatId,
        subagent_id: SubagentId,
    },
    OpenBackgroundTask {
        chat_id: ChatId,
        task_id: BackgroundTaskId,
    },
    LoadBackgroundTaskOutput {
        chat_id: ChatId,
        task_id: BackgroundTaskId,
    },
    StopBackgroundTask {
        chat_id: ChatId,
        task_id: BackgroundTaskId,
    },
    ProceedArtifact {
        chat_id: ChatId,
        artifact_id: SharedString,
        title: SharedString,
        path: Option<SharedString>,
    },
    OpenArtifact {
        chat_id: ChatId,
        title: SharedString,
        path: Option<SharedString>,
    },
    ReopenAsyncQuestion {
        chat_id: ChatId,
        message_id: SharedString,
    },
    ForkTurn {
        chat_id: ChatId,
        turn: u32,
        preview: Option<SharedString>,
        is_latest_turn: bool,
    },
    RewindTurn {
        chat_id: ChatId,
        turn: u32,
        preview: Option<SharedString>,
        capabilities: RewindCapabilities,
    },
    LoadOlderHistory {
        chat_id: ChatId,
        before_index: usize,
    },
    FindQueryChanged {
        chat_id: ChatId,
        query: String,
        case_sensitive: bool,
        before_index: usize,
    },
    LoadEarlierFindMatch {
        chat_id: ChatId,
        query: String,
        case_sensitive: bool,
        before_index: usize,
    },
    SlotsChanged {
        chat_id: ChatId,
        phase_changed: bool,
        title_changed: bool,
        composer_slots_changed: bool,
        activity_cleared: bool,
    },
    MetricsChanged {
        chat_id: ChatId,
        metrics: Option<ChatTurnMetrics>,
    },
    PlanDockedChanged {
        chat_id: ChatId,
        docked: bool,
    },
    SubagentsDockedChanged {
        chat_id: ChatId,
        docked: bool,
    },
    MinimapChanged {
        chat_id: ChatId,
        state: MinimapSyncState,
    },
    FocusComposer,
}

/// Identifies which message currently owns the single visible bottom quick-action bar.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum MessageActionTarget {
    User(SharedString),
    AgentTurn(u32),
}

/// Summary returned after applying a batch of `ChatPatch` updates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PatchApplySummary {
    pub items_changed: bool,
    pub phase_changed: bool,
    pub title_changed: bool,
    pub composer_slots_changed: bool,
    pub revision_gap: bool,
}

/// Consolidated per-frame bounds probe populated by row canvases and read once after list layout.
#[derive(Default)]
struct FrameLayoutProbe {
    plan_card_bounds: Option<Bounds<Pixels>>,
    active_subagent_bounds: Vec<Bounds<Pixels>>,
    row_bounds: Vec<(usize, f32, f32)>,
    viewport_bounds: Bounds<Pixels>,
}

#[derive(Default)]
pub(super) struct AssistantParseSlot {
    pub(super) item_gen: u64,
    pub(super) in_flight: Option<InFlightAssistantParse>,
    pub(super) pending_followup: Option<PendingAssistantParse>,
    pub(super) last_applied_version: u64,
}

#[derive(Clone, Copy)]
pub(super) struct InFlightAssistantParse {
    pub(super) epoch: u64,
    pub(super) item_gen: u64,
    pub(super) item_version: u64,
    pub(super) streaming: bool,
}

#[derive(Clone, Copy)]
pub(super) struct PendingAssistantParse {
    pub(super) count_reconcile: bool,
    pub(super) refresh_minimap: bool,
}

/// Cached lightweight selection metadata reused across renders without concatenating full text.
struct CachedSelectionMeta {
    selection: TranscriptSelection,
    rows_generation: u64,
    has_text: bool,
    detected: Option<DetectedTarget>,
    in_shell_block: bool,
}

/// Mutually-exclusive floating popup menu owned by `ChatView`.
pub(super) enum TranscriptPopupMenu {
    SelectionContext(Point<Pixels>),
    Link(LinkMenuState),
    ImageContext(ImageContextMenuState),
}

/// Virtualized transcript view hosting one conversation's `ListState`, incremental `TranscriptGrouper`,
/// expansion toggles, scroll-to-bottom button, and top-proximity history pagination.
pub struct ChatView {
    chat_id: ChatId,
    workspace_name: SharedString,
    workspace_root: Option<SharedString>,
    image_loader: Option<ImageByteLoader>,
    html_loader: Option<HtmlDocumentLoader>,
    local_media_epoch: u64,
    auto_load_external_images: bool,
    focus_handle: FocusHandle,
    list_state: ListState,
    grouper: TranscriptGrouper,
    items: Vec<TranscriptItem>,
    item_bytes: Vec<usize>,
    cached_items_bytes: usize,
    item_versions: Vec<u64>,
    next_item_version: u64,
    pending_user_messages: Vec<UserMessageItem>,
    pending_status_label: Option<SharedString>,
    optimistic_turn_started_at_ms: Option<u64>,
    optimistic_previous_phase: Option<ChatPhase>,
    next_optimistic_seq: u64,
    cursor: ViewCursor,
    slots: ViewSlots,
    attention_subagents: HashSet<SubagentId>,
    latest_activity_at_ms: Option<u64>,
    fork_info: Option<ForkBannerInfo>,
    chat_width: ChatWidthPreference,
    compact_subagent_mode: bool,
    suppress_empty_hint: bool,
    pub(super) side_chat_action_enabled: bool,
    expanded_work_groups: AnimatedDisclosureSet,
    expanded_plan_chips: AnimatedDisclosureSet,
    semantic_groups: AnimatedDisclosureSet,
    expanded_tool_steps: AnimatedDisclosureSet,
    expanded_subagent_groups: AnimatedDisclosureSet,
    expanded_subagent_cards: AnimatedDisclosureSet,
    expanded_background_tasks: AnimatedDisclosureSet,
    bg_task_outputs: HashMap<BackgroundTaskId, BackgroundTaskOutputState>,
    expanded_diff_footers: AnimatedDisclosureSet,
    expanded_diff_file_lists: HashSet<SharedString>,
    expanded_diff_files: AnimatedDisclosureSet,
    expanded_diff_bodies: HashSet<SharedString>,
    expanded_code_blocks: HashSet<SharedString>,
    markdown_view_toggles: HashSet<SharedString>,
    table_col_widths: FxHashMap<SharedString, TableColWidths>,
    stream_fade_items: HashMap<TranscriptItemId, StreamFadeItemState>,
    stream_fade_states: Rc<RefCell<StreamFadeStateStore>>,
    hovered_message_row: Option<(SharedString, MessageActionTarget)>,
    cached_row_index_by_key: FxHashMap<SharedString, usize>,
    cached_turns_with_footer: FxHashSet<u32>,
    cached_user_seq_by_id: FxHashMap<TranscriptItemId, usize>,
    cached_changed_file_count: Cell<Option<usize>>,
    rows_generation: u64,
    cached_inline_plan_row_index: Option<usize>,
    cached_active_subagent_row_indices: SmallVec<[usize; 4]>,
    cached_latest_action_row_index: Option<usize>,
    cached_active_action_target: Option<MessageActionTarget>,
    show_scroll_to_bottom: bool,
    scrolling_to_bottom: bool,
    show_top_fade: bool,
    plan_docked: bool,
    subagents_docked: bool,
    outline_entries: Vec<OutlineEntry>,
    minimap_preview_cache: MinimapPreviewCache,
    minimap_turns: Rc<[MinimapTurn]>,
    active_turn_index: Option<usize>,
    pinned_jump_turn: Option<usize>,
    minimap_left_gutter_px: f32,
    minimap_viewport_height_px: f32,
    frame_probe: Rc<RefCell<FrameLayoutProbe>>,
    row_callbacks: ChatRowCallbacks,
    selection: Option<TranscriptSelection>,
    cached_selection_meta: RefCell<Option<CachedSelectionMeta>>,
    selection_extract_seq: u64,
    dragging_selection: bool,
    drag_origin: Option<Point<Pixels>>,
    drag_primary_modifier: bool,
    selection_menu_open: bool,
    popup_menu: Option<TranscriptPopupMenu>,
    popup_menu_epoch: u64,
    selection_registry: Rc<RefCell<SelectionRegistry>>,
    find: ChatFindState,
    auto_scroll_pointer: Rc<Cell<Option<Point<Pixels>>>>,
    auto_scroll_task: Option<Task<()>>,
    loading_older_history: bool,
    elapsed_ticker: Option<Task<()>>,
    render_window: Option<AnyWindowHandle>,
    window_visible: bool,
    frame_rate_limit: FrameRateLimit,
    display_refresh_interval: Option<Duration>,
    deferred_rows_dirty: bool,
    deferred_minimap_dirty: bool,
    tail_streaming_delta_only: bool,
    last_stream_reconcile_at: Option<Instant>,
    deferred_flush_task: Option<Task<()>>,
    pending_vsync_flush: bool,
    vsync_flush_generation: u64,
    assistant_parse_epoch: u64,
    assistant_parse_slots: FxHashMap<TranscriptItemId, AssistantParseSlot>,
    reconcile_count: Cell<usize>,
    render_count: Cell<usize>,
    external_scrollbar_view: Option<EntityId>,
    last_scrollbar_sync: Rc<Cell<(u32, u32)>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ChatViewEvent> for ChatView {}

impl Focusable for ChatView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Self-contained host managing a `ChatView`'s isolated flat-`PaneSlot` scrollbar overlay so
/// callers never touch `ListState`, padding constants, or raw scrollbar `EntityId` wiring.
pub struct ChatTranscriptHost {
    scrollbar: Entity<ListScrollbarView>,
}

impl ChatTranscriptHost {
    pub fn new(cx: &mut App) -> Self {
        Self {
            scrollbar: cx.new(ListScrollbarView::new),
        }
    }

    pub fn bind_chat(&self, chat: &Entity<ChatView>, cx: &mut App) {
        let scrollbar_id = self.scrollbar.entity_id();

        let (list_state, list_padding) = chat.update(cx, |view, _| {
            view.set_external_scrollbar(Some(scrollbar_id));

            (view.list_state(), view.list_vertical_padding())
        });

        let chat_entity_id = chat.entity_id();

        self.scrollbar.update(cx, |sb, cx| {
            sb.set_target(
                list_state,
                chat_entity_id,
                list_padding,
                Some(Scrollbar::DEFAULT_AUTO_HIDE_DELAY),
                cx,
            );
        });
    }

    pub fn clear(&self, cx: &mut App) {
        self.scrollbar.update(cx, |sb, cx| {
            sb.clear(cx);
        });
    }

    /// Renders `chat` and its isolated scrollbar (plus an optional left minimap) as flat,
    /// non-nested `PaneSlot` islands inside a relative viewport container.
    pub fn render_stage(
        &self,
        chat: Entity<ChatView>,
        minimap: Option<Entity<MinimapView>>,
    ) -> Div {
        let mut stage = div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .child(PaneSlot::fill(chat));

        if let Some(minimap) = minimap {
            stage = stage.child(PaneSlot::overlay_left(
                minimap,
                px(MINIMAP_OVERLAY_WIDTH_PX),
            ));
        }

        stage.child(PaneSlot::overlay_right(
            self.scrollbar.clone(),
            SCROLLBAR_TRACK_WIDTH,
        ))
    }
}

impl ChatView {
    pub fn new(
        chat_id: ChatId,
        workspace_name: impl Into<SharedString>,
        chat_width: ChatWidthPreference,
        cx: &mut Context<Self>,
    ) -> Self {
        let list_state = ListState::new(0, ListAlignment::Bottom, px(LIST_OVERDRAW_PX))
            .estimate_unmeasured_heights();

        list_state.set_follow_mode(FollowMode::Tail);

        let weak_self = cx.weak_entity();
        let list_for_handler = list_state.clone();

        list_state.set_scroll_handler(move |event, _window, cx| {
            let Some(entity) = weak_self.upgrade() else {
                return;
            };

            let visible_range = event.visible_range.clone();
            let visible_start = visible_range.start;
            let list_handle = list_for_handler.clone();

            // `ListState` holds a mutable `RefCell` borrow while invoking `scroll_handler`, so
            // querying pixel offsets or tail state must be deferred until the handler returns.
            cx.defer(move |cx| {
                let is_following_tail = list_handle.is_following_tail();
                let scroll_top_px = -f32::from(list_handle.scroll_px_offset_for_scrollbar().y);
                let scrollbar_dragging = list_handle.is_scrollbar_dragging();

                let near_top = scroll_top_px <= HISTORY_PREFETCH_THRESHOLD_PX || visible_start <= 3;

                let raw_show_button = compute_show_scroll_to_bottom(&list_handle);

                entity.update(cx, |this, cx| {
                    if scrollbar_dragging || is_following_tail {
                        this.pinned_jump_turn = None;
                    }

                    let mut should_notify = this.reconcile_scroll_chrome(
                        raw_show_button,
                        scrollbar_dragging,
                        scroll_top_px,
                    );

                    // Only trigger a ChatView re-render for dock tracking when the plan card or
                    // an active subagent row is inside the visible range; when strictly
                    // outside `visible_range`, update the docked flag directly without re-rendering
                    // on every scroll tick across the rest of the transcript.
                    if let Some(plan_idx) = this.cached_inline_plan_row_index {
                        if visible_range.contains(&plan_idx) {
                            let strictly_interior =
                                plan_idx > visible_range.start && plan_idx + 1 < visible_range.end;

                            if strictly_interior {
                                if this.plan_docked {
                                    this.set_plan_docked(false, cx);
                                }
                            } else {
                                should_notify = true;
                            }
                        } else if !this.plan_docked {
                            this.set_plan_docked(true, cx);
                        }
                    }

                    if !this.compact_subagent_mode && this.has_active_subagents() {
                        let any_interior =
                            this.cached_active_subagent_row_indices.iter().any(|&idx| {
                                visible_range.contains(&idx)
                                    && idx > visible_range.start
                                    && idx + 1 < visible_range.end
                            });

                        if any_interior {
                            if this.subagents_docked {
                                this.set_subagents_docked(false, cx);
                            }
                        } else {
                            let any_in_range = this
                                .cached_active_subagent_row_indices
                                .iter()
                                .any(|idx| visible_range.contains(idx));

                            if any_in_range {
                                should_notify = true;
                            } else if !this.subagents_docked {
                                this.set_subagents_docked(true, cx);
                            }
                        }
                    }

                    if near_top && this.has_more_history() && !this.loading_older_history {
                        this.loading_older_history = true;
                        should_notify = true;

                        cx.emit(ChatViewEvent::LoadOlderHistory {
                            chat_id: this.chat_id.clone(),
                            before_index: this.cursor.start_index,
                        });
                    }

                    if should_notify {
                        cx.notify();
                    }
                });
            });
        });

        let mut last_typography = {
            let t = cx.theme();

            (
                t.typography.body_font_size.to_bits(),
                t.typography.body_line_height.to_bits(),
                t.prose_font_family.clone(),
            )
        };

        let theme_sub = cx.observe_global::<Theme>(move |this, cx| {
            let t = cx.theme();

            let next_typography = (
                t.typography.body_font_size.to_bits(),
                t.typography.body_line_height.to_bits(),
                t.prose_font_family.clone(),
            );

            if last_typography != next_typography {
                last_typography = next_typography;

                this.list_state.remeasure();
            }

            sync_html_webview_theme(cx);

            cx.notify();
        });

        let diff_theme_sub = cx.observe_global::<DiffThemeColors>(|_this, cx| cx.notify());

        let owner_id = cx.entity_id();

        let release_sub = cx.on_release(move |_this, cx| {
            release_owner_html_previews(owner_id, cx);
            flush_pending_image_gpu_drops(cx);
            flush_pending_mermaid_gpu_drops(cx);
            flush_pending_math_gpu_drops(cx);
        });

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            this.sync_find_input_locale(cx);

            cx.notify();
        });

        let focus_handle = cx.focus_handle();
        let row_callbacks = ChatRowCallbacks::new(cx.weak_entity());

        Self {
            chat_id,
            workspace_name: workspace_name.into(),
            workspace_root: None,
            image_loader: None,
            html_loader: None,
            focus_handle,
            list_state,
            grouper: TranscriptGrouper::new(),
            items: Vec::new(),
            item_bytes: Vec::new(),
            cached_items_bytes: 0,
            item_versions: Vec::new(),
            next_item_version: 1,
            pending_user_messages: Vec::new(),
            pending_status_label: None,
            optimistic_turn_started_at_ms: None,
            optimistic_previous_phase: None,
            next_optimistic_seq: 0,
            cursor: ViewCursor::default(),
            slots: ViewSlots::default(),
            attention_subagents: HashSet::new(),
            latest_activity_at_ms: None,
            fork_info: None,
            chat_width,
            compact_subagent_mode: false,
            suppress_empty_hint: false,
            side_chat_action_enabled: false,
            expanded_work_groups: AnimatedDisclosureSet::new(),
            expanded_plan_chips: AnimatedDisclosureSet::new(),
            semantic_groups: AnimatedDisclosureSet::new(),
            expanded_tool_steps: AnimatedDisclosureSet::new(),
            expanded_subagent_groups: AnimatedDisclosureSet::new(),
            expanded_subagent_cards: AnimatedDisclosureSet::new(),
            expanded_background_tasks: AnimatedDisclosureSet::new(),
            bg_task_outputs: HashMap::new(),
            expanded_diff_footers: AnimatedDisclosureSet::new(),
            expanded_diff_file_lists: HashSet::new(),
            expanded_diff_files: AnimatedDisclosureSet::new(),
            expanded_diff_bodies: HashSet::new(),
            expanded_code_blocks: HashSet::new(),
            markdown_view_toggles: HashSet::new(),
            table_col_widths: FxHashMap::default(),
            local_media_epoch: 1,
            auto_load_external_images: false,
            stream_fade_items: HashMap::new(),
            stream_fade_states: Rc::new(RefCell::new(StreamFadeStateStore::new())),
            hovered_message_row: None,
            cached_row_index_by_key: FxHashMap::default(),
            cached_turns_with_footer: FxHashSet::default(),
            cached_user_seq_by_id: FxHashMap::default(),
            cached_changed_file_count: Cell::new(Some(0)),
            rows_generation: 0,
            cached_inline_plan_row_index: None,
            cached_active_subagent_row_indices: SmallVec::new(),
            cached_latest_action_row_index: None,
            cached_active_action_target: None,
            show_scroll_to_bottom: false,
            scrolling_to_bottom: false,
            show_top_fade: false,
            plan_docked: false,
            subagents_docked: false,
            outline_entries: Vec::new(),
            minimap_preview_cache: MinimapPreviewCache::default(),
            minimap_turns: Rc::from([]),
            active_turn_index: None,
            pinned_jump_turn: None,
            minimap_left_gutter_px: 80.0,
            minimap_viewport_height_px: 640.0,
            frame_probe: Rc::new(RefCell::new(FrameLayoutProbe {
                row_bounds: Vec::with_capacity(32),
                ..FrameLayoutProbe::default()
            })),
            row_callbacks,
            selection: None,
            cached_selection_meta: RefCell::new(None),
            selection_extract_seq: 0,
            dragging_selection: false,
            drag_origin: None,
            drag_primary_modifier: false,
            selection_menu_open: false,
            popup_menu: None,
            popup_menu_epoch: 0,
            selection_registry: Rc::new(RefCell::new(SelectionRegistry::default())),
            find: ChatFindState::default(),
            auto_scroll_pointer: Rc::new(Cell::new(None)),
            auto_scroll_task: None,
            loading_older_history: false,
            elapsed_ticker: None,
            render_window: None,
            window_visible: true,
            frame_rate_limit: FrameRateLimit::Vsync,
            display_refresh_interval: None,
            deferred_rows_dirty: false,
            deferred_minimap_dirty: false,
            tail_streaming_delta_only: false,
            last_stream_reconcile_at: None,
            deferred_flush_task: None,
            pending_vsync_flush: false,
            vsync_flush_generation: 0,
            assistant_parse_epoch: 0,
            assistant_parse_slots: FxHashMap::default(),
            reconcile_count: Cell::new(0),
            render_count: Cell::new(0),
            external_scrollbar_view: None,
            last_scrollbar_sync: Rc::new(Cell::new((0, 0))),
            _subscriptions: vec![theme_sub, diff_theme_sub, release_sub, locale_sub],
        }
    }

    pub fn chat_id(&self) -> &ChatId {
        &self.chat_id
    }

    /// Estimates UI-side heap memory held by this `ChatView` (transcript copy, grouper rows,
    /// background task output cache, minimap/outline metadata, and selection/find state).
    pub fn estimate_memory_bytes(&self) -> usize {
        let items_bytes = self.cached_items_bytes;

        let pending_user_bytes: usize = self
            .pending_user_messages
            .iter()
            .map(|msg| size_of::<UserMessageItem>() + msg.text.capacity())
            .sum();

        let bg_outputs_bytes: usize = self
            .bg_task_outputs
            .values()
            .map(|output| {
                let text_len = match output {
                    BackgroundTaskOutputState::Loading => 0,
                    BackgroundTaskOutputState::Loaded(pre) => pre.estimated_bytes(),
                };

                size_of::<(BackgroundTaskId, BackgroundTaskOutputState)>() + text_len
            })
            .sum();

        let outline_bytes = self.outline_entries.capacity() * size_of::<OutlineEntry>()
            + self
                .outline_entries
                .iter()
                .map(|entry| {
                    entry.user_preview.len()
                        + entry.assistant_preview.as_ref().map_or(0, |s| s.len())
                })
                .sum::<usize>();

        let minimap_bytes = self.minimap_turns.len() * size_of::<MinimapTurn>()
            + self
                .minimap_turns
                .iter()
                .map(|turn| {
                    turn.user_preview.len() + turn.assistant_preview.as_ref().map_or(0, |s| s.len())
                })
                .sum::<usize>();

        let row_index_bytes = self.cached_row_index_by_key.capacity()
            * (size_of::<(SharedString, usize)>() + 1)
            + self
                .cached_row_index_by_key
                .keys()
                .map(|key| key.len())
                .sum::<usize>();

        let stream_fade_bytes = self.stream_fade_items.capacity()
            * (size_of::<(TranscriptItemId, StreamFadeItemState)>() + 1);

        let grouper_bytes = self.grouper.estimated_bytes();

        size_of::<Self>()
            + self.items.capacity() * size_of::<TranscriptItem>()
            + items_bytes
            + pending_user_bytes
            + bg_outputs_bytes
            + outline_bytes
            + minimap_bytes
            + row_index_bytes
            + stream_fade_bytes
            + grouper_bytes
    }

    pub(crate) fn list_state(&self) -> ListState {
        self.list_state.clone()
    }

    pub fn viewport_bounds(&self) -> Bounds<Pixels> {
        self.list_state.viewport_bounds()
    }

    pub(crate) fn list_vertical_padding(&self) -> Pixels {
        px(LIST_VERTICAL_PADDING_PX)
    }

    /// Delegates scrollbar rendering to an external sibling `ListScrollbarView` so scrollbar hover
    /// and 30 FPS auto-hide fades never invalidate this pane's `PaneSlot` cache.
    pub(crate) fn set_external_scrollbar(&mut self, view_id: Option<EntityId>) {
        self.external_scrollbar_view = view_id;
    }

    /// Configures compact embedded mode used inside `SubagentSheet` (hides turn fork/rewind
    /// actions and suppresses minimap notifications).
    pub fn set_compact_subagent_mode(&mut self, compact: bool, cx: &mut Context<Self>) {
        if self.compact_subagent_mode != compact {
            self.compact_subagent_mode = compact;

            cx.notify();
        }
    }

    /// Suppresses the built-in empty transcript prompt hint when the host renders its own
    /// empty-state overlay (such as `SideChatPane`).
    pub fn set_suppress_empty_hint(&mut self, suppress: bool) {
        self.suppress_empty_hint = suppress;
    }

    /// Controls whether selection menus offer the "Side Question" action for quoting text
    /// into the right sidebar (enabled for main chats and subagent drawers, disabled inside
    /// `SideChatPane` itself).
    pub fn set_side_chat_action_enabled(&mut self, enabled: bool) {
        self.side_chat_action_enabled = enabled;
    }

    pub fn set_render_window(&mut self, window: Option<AnyWindowHandle>) {
        self.render_window = window;
    }

    pub fn is_window_visible(&self) -> bool {
        self.window_visible
    }

    pub fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.window_visible == visible {
            return;
        }

        self.window_visible = visible;

        if !visible {
            self.clear_deferred_stream_flush(false);

            self.elapsed_ticker = None;

            self.stream_fade_items.clear();
            self.stream_fade_states.borrow_mut().clear();

            return;
        }

        self.sync_elapsed_ticker(cx);

        if self.deferred_rows_dirty || self.deferred_minimap_dirty {
            self.flush_deferred_stream_updates(cx);
        }
    }

    pub fn set_frame_rate_limit(&mut self, limit: FrameRateLimit, cx: &mut Context<Self>) {
        if self.frame_rate_limit == limit {
            return;
        }

        self.frame_rate_limit = limit;

        if self.window_visible && (self.deferred_rows_dirty || self.deferred_minimap_dirty) {
            self.deferred_flush_task = None;

            self.flush_deferred_stream_updates(cx);
        }
    }

    pub fn set_display_refresh_interval(&mut self, interval: Option<Duration>) {
        self.display_refresh_interval = interval;
    }

    pub fn reconcile_count(&self) -> usize {
        self.reconcile_count.get()
    }

    pub fn has_deferred_updates(&self) -> bool {
        self.deferred_rows_dirty || self.deferred_minimap_dirty
    }

    pub fn is_elapsed_ticker_active(&self) -> bool {
        self.elapsed_ticker.is_some()
    }

    pub fn set_image_loader(&mut self, loader: ImageByteLoader) {
        self.image_loader = Some(loader);
    }

    pub fn set_html_loader(&mut self, loader: HtmlDocumentLoader) {
        self.html_loader = Some(loader);
    }

    pub fn set_auto_load_external_images(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.auto_load_external_images != enabled {
            self.auto_load_external_images = enabled;

            self.list_state.remeasure();

            cx.notify();
        }
    }

    pub fn bump_local_media_epoch(&mut self) {
        self.local_media_epoch = self.local_media_epoch.wrapping_add(1).max(1);
    }

    pub(super) fn set_popup_menu(&mut self, menu: TranscriptPopupMenu) {
        self.popup_menu_epoch = self.popup_menu_epoch.wrapping_add(1);
        self.popup_menu = Some(menu);
    }

    pub(super) fn clear_selection_context_menu(&mut self) -> bool {
        if matches!(
            self.popup_menu,
            Some(TranscriptPopupMenu::SelectionContext(_))
        ) {
            self.popup_menu = None;

            true
        } else {
            false
        }
    }

    pub(super) fn dismiss_popup_menu_if_epoch(&mut self, epoch: u64, cx: &mut Context<Self>) {
        if self.popup_menu_epoch == epoch && self.popup_menu.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn open_image_context_menu(
        &mut self,
        request: ImageContextMenuRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if request.gallery.images.is_empty() {
            return;
        }

        let target_idx = request
            .gallery
            .initial_index
            .min(request.gallery.images.len() - 1);

        let relative_path = match &request.gallery.images[target_idx].source {
            ImageSourceRef::LocalFile { path } => self.resolve_relative_path(path.as_ref()),
            _ => None,
        };

        self.cancel_pending_drag(cx);

        self.selection_menu_open = false;

        window.focus(&self.focus_handle, cx);

        self.set_popup_menu(TranscriptPopupMenu::ImageContext(ImageContextMenuState {
            position: request.position,
            gallery: ImageLightboxRequest {
                images: request.gallery.images,
                initial_index: target_idx,
            },
            relative_path,
        }));

        cx.notify();
    }

    fn copy_image_from_context_menu(&self, source: ImageSourceRef, cx: &mut Context<Self>) {
        let loader = self.image_loader.clone();

        spawn_copy_image_to_clipboard(
            move || load_gpui_image_for_clipboard(&source, loader.as_ref()),
            |_view, outcome, cx| match outcome {
                Ok(()) => cx.emit(ChatViewEvent::ImageActionNotice(ImageActionNotice::Copied)),
                Err(err) => cx.emit(ChatViewEvent::ImageActionNotice(
                    ImageActionNotice::CopyFailed(SharedString::from(err)),
                )),
            },
            cx,
        );
    }

    fn save_image_from_context_menu(&self, item: ImageGalleryItem, cx: &mut Context<Self>) {
        let suggested_name = suggested_image_filename(&item);
        let source_for_dir = item.source.clone();
        let workspace_root = self.workspace_root.clone();
        let source = item.source;
        let loader = self.image_loader.clone();

        spawn_save_image_with_prompt(
            move || default_image_save_dir(&source_for_dir, workspace_root.as_deref()),
            suggested_name,
            move || load_raw_image_bytes_for_export(&source, loader.as_ref()).map(|res| res.bytes),
            |_view, outcome, cx| match outcome {
                Ok(Some(filename)) => cx.emit(ChatViewEvent::ImageActionNotice(
                    ImageActionNotice::Saved(filename),
                )),
                Ok(None) => {}
                Err(err) => cx.emit(ChatViewEvent::ImageActionNotice(
                    ImageActionNotice::SaveFailed(SharedString::from(err)),
                )),
            },
            cx,
        );
    }

    pub fn cursor(&self) -> ViewCursor {
        self.cursor
    }

    pub fn slots(&self) -> &ViewSlots {
        &self.slots
    }

    pub fn items(&self) -> &[TranscriptItem] {
        &self.items
    }

    pub fn registered_min_fade_alpha(&self, row_key_prefix: &str) -> Option<f32> {
        self.selection_registry
            .borrow()
            .segments()
            .iter()
            .filter(|seg| seg.id.row_key.as_ref().starts_with(row_key_prefix))
            .filter_map(|seg| seg.min_fade_alpha)
            .reduce(f32::min)
    }

    fn rebuild_attention_subagents(&mut self) {
        self.attention_subagents.clear();

        self.attention_subagents.extend(
            self.slots
                .pending_permissions
                .iter()
                .filter_map(|p| p.subagent_id.clone())
                .chain(
                    self.slots
                        .pending_questions
                        .as_deref()
                        .unwrap_or(&[])
                        .iter()
                        .filter(|q| q.blocks_turn())
                        .filter_map(|q| q.subagent_id.clone()),
                )
                .chain(
                    self.slots
                        .pending_url_elicitations
                        .as_deref()
                        .unwrap_or(&[])
                        .iter()
                        .filter_map(|u| u.subagent_id.clone()),
                ),
        );
    }

    fn prune_expired_stream_fades(&mut self, now: Instant) {
        let before = self.stream_fade_items.len();

        self.stream_fade_items.retain(|_, state| {
            !matches!(state, StreamFadeItemState::SettlingUntil(deadline) if now >= *deadline)
        });

        if self.stream_fade_items.len() != before {
            let active = &self.stream_fade_items;

            self.stream_fade_states
                .borrow_mut()
                .retain_items(|item_id| active.contains_key(item_id));
        }
    }

    fn mark_item_streaming(
        &mut self,
        item_id: &TranscriptItemId,
        now: Instant,
        duration_ms: u64,
        upgrade_animate_initial: bool,
    ) {
        if duration_ms == 0 {
            return;
        }

        match self.stream_fade_items.get_mut(item_id) {
            Some(StreamFadeItemState::Streaming {
                animate_initial,
                last_update_at,
            }) => {
                if upgrade_animate_initial {
                    *animate_initial = true;
                }

                *last_update_at = Some(now);
            }
            Some(slot) => {
                *slot = StreamFadeItemState::Streaming {
                    animate_initial: true,
                    last_update_at: Some(now),
                };
            }
            None => {
                self.stream_fade_items.insert(
                    item_id.clone(),
                    StreamFadeItemState::Streaming {
                        animate_initial: true,
                        last_update_at: Some(now),
                    },
                );
            }
        }
    }

    fn mark_item_settling(&mut self, item_id: &TranscriptItemId, now: Instant, duration_ms: u64) {
        if duration_ms == 0 {
            self.stream_fade_items.remove(item_id);
            self.stream_fade_states.borrow_mut().remove_item(item_id);

            return;
        }

        if matches!(
            self.stream_fade_items.get(item_id),
            Some(StreamFadeItemState::Streaming { .. })
        ) {
            let deadline = now + Duration::from_millis(duration_ms + STREAM_FADE_SETTLE_GRACE_MS);

            self.stream_fade_items.insert(
                item_id.clone(),
                StreamFadeItemState::SettlingUntil(deadline),
            );
        }
    }

    fn settle_all_streaming_fades(&mut self, now: Instant, duration_ms: u64) {
        if duration_ms == 0 {
            self.stream_fade_items.clear();
            self.stream_fade_states.borrow_mut().clear();

            return;
        }

        let deadline = now + Duration::from_millis(duration_ms + STREAM_FADE_SETTLE_GRACE_MS);

        for state in self.stream_fade_items.values_mut() {
            if matches!(state, StreamFadeItemState::Streaming { .. }) {
                *state = StreamFadeItemState::SettlingUntil(deadline);
            }
        }
    }

    pub fn row_count(&self) -> usize {
        self.grouper.len()
    }

    pub fn rows(&self) -> &[Rc<PreparedRow>] {
        self.grouper.rows()
    }

    /// Returns a compact plain-text preview of the latest assistant reply for Task Feed cards.
    pub fn latest_assistant_preview(&self) -> Option<String> {
        for row in self.grouper.rows().iter().rev() {
            if let PreparedRow::AssistantMarkdown(assistant) = row.as_ref()
                && let Some(preview) = assistant.preview_text.as_deref()
            {
                let compact = truncate_preview_text(preview, 200);

                if !compact.is_empty() {
                    return Some(compact);
                }
            }
        }

        for item in self.items.iter().rev() {
            if let TranscriptItem::AssistantMessage(msg) = item
                && let Some(preview) = format_assistant_reply_preview(&msg.text, 200)
            {
                return Some(preview);
            }
        }

        None
    }

    /// Counts distinct edited file paths across tool diffs in the loaded transcript window.
    pub fn changed_file_count(&self) -> usize {
        if let Some(cached) = self.cached_changed_file_count.get() {
            return cached;
        }

        let mut paths = HashSet::new();

        for item in &self.items {
            if let TranscriptItem::ToolCall(tool) = item
                && let Some(diffs) = &tool.diffs
            {
                for diff in diffs {
                    paths.insert(diff.path.as_str());
                }
            }
        }

        let count = paths.len();

        self.cached_changed_file_count.set(Some(count));

        count
    }

    pub fn has_more_history(&self) -> bool {
        self.cursor.start_index > 0
    }

    pub fn latest_activity_at_ms(&self) -> Option<u64> {
        self.latest_activity_at_ms
    }

    pub fn show_scroll_to_bottom(&self) -> bool {
        self.show_scroll_to_bottom
    }

    pub fn inline_plan_row_index(&self) -> Option<usize> {
        self.cached_inline_plan_row_index
    }

    pub fn is_plan_docked(&self) -> bool {
        self.plan_docked
    }

    pub fn is_subagents_docked(&self) -> bool {
        self.subagents_docked
    }

    pub fn scroll_to_top(&mut self, cx: &mut Context<Self>) {
        self.pinned_jump_turn = None;
        self.scrolling_to_bottom = false;

        self.list_state.scroll_to(ListOffset {
            item_ix: 0,
            offset_in_item: px(0.0),
        });

        cx.notify();
    }

    pub fn minimap_sync_state(&self) -> MinimapSyncState {
        MinimapSyncState {
            turns: Rc::clone(&self.minimap_turns),
            active_turn_index: self.active_turn_index,
            left_gutter_px: self.minimap_left_gutter_px,
            viewport_height_px: self.minimap_viewport_height_px,
        }
    }

    pub fn set_outline_entries(&mut self, entries: Vec<OutlineEntry>, cx: &mut Context<Self>) {
        if self.outline_entries == entries {
            return;
        }

        self.outline_entries = entries;

        self.rebuild_minimap_turns(cx);
    }

    pub fn jump_to_turn_row(
        &mut self,
        turn_index: usize,
        row_index: usize,
        cx: &mut Context<Self>,
    ) {
        let clamped_turn = turn_index.min(self.minimap_turns.len().saturating_sub(1));

        self.pinned_jump_turn = Some(clamped_turn);
        self.scrolling_to_bottom = false;

        if self.active_turn_index != Some(clamped_turn) {
            self.active_turn_index = Some(clamped_turn);

            self.emit_minimap_state(cx);
        }

        self.list_state.scroll_to_smooth(ListOffset {
            item_ix: row_index,
            offset_in_item: px(0.0),
        });

        cx.notify();
    }

    pub fn jump_to_item_id(&mut self, item_id: &TranscriptItemId, cx: &mut Context<Self>) -> bool {
        let Some((turn_index, row_index)) =
            self.minimap_turns
                .iter()
                .enumerate()
                .find_map(|(idx, turn)| {
                    (&turn.item_id == item_id).then_some(turn.row_index.map(|row| (idx, row)))?
                })
        else {
            return false;
        };

        self.jump_to_turn_row(turn_index, row_index, cx);

        true
    }

    /// Scrolls smoothly to any loaded transcript item (user message, assistant reply, artifact,
    /// notice, Q&A receipt, subagent, background task, thought, or tool call inside a work group).
    /// Returns `false` if the target item is not yet inside the loaded transcript window.
    pub fn jump_to_search_hit(
        &mut self,
        item_id: &TranscriptItemId,
        hint_turn: Option<u32>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.jump_to_item_id(item_id, cx) {
            return true;
        }

        let target_id_str = item_id.as_str();
        let notice_key = format!("notice-{target_id_str}");
        let qa_key = format!("qa-{target_id_str}");

        let direct_row_index = self
            .grouper
            .rows()
            .iter()
            .position(|row| match row.as_ref() {
                PreparedRow::UserMessage(r) => &r.item_id == item_id,
                PreparedRow::AssistantMarkdown(r) => &r.item_id == item_id,
                PreparedRow::Artifact(r) => &r.item_id == item_id,
                PreparedRow::Notice(r) => r.key.as_ref() == notice_key,
                PreparedRow::QuestionAnswer(r) => r.key.as_ref() == qa_key,
                PreparedRow::SubagentGroup(r) => r.entries.iter().any(|e| &e.item_id == item_id),
                PreparedRow::BackgroundTaskGroup(r) => {
                    r.entries.iter().any(|e| &e.item_id == item_id)
                }
                PreparedRow::WorkGroup(r) => r.semantic_groups.iter().any(|g| {
                    g.steps.iter().any(|step| match step {
                        WorkStep::Thought { item_id: id, .. } => id == item_id,
                        _ => false,
                    })
                }),
                _ => false,
            });

        let resolved_row_index = direct_row_index.or_else(|| {
            // Confirm the item is present in the loaded window before falling back to its turn.
            let loaded_item = self.items.iter().find(|item| item.id() == item_id)?;
            let target_turn = hint_turn.unwrap_or_else(|| loaded_item.turn());

            // Prefer the WorkGroup row for tool/thought/plan hits in that turn, then any row in that turn.
            self.grouper
                .rows()
                .iter()
                .position(|row| matches!(row.as_ref(), PreparedRow::WorkGroup(r) if r.turn == target_turn))
                .or_else(|| {
                    self.grouper.rows().iter().position(|row| match row.as_ref() {
                        PreparedRow::AssistantMarkdown(r) => r.turn == target_turn,
                        PreparedRow::UserMessage(r) => r.turn == target_turn,
                        PreparedRow::Notice(r) => r.turn == target_turn,
                        PreparedRow::QuestionAnswer(r) => r.turn == target_turn,
                        PreparedRow::Artifact(r) => r.turn == target_turn,
                        PreparedRow::SubagentGroup(r) => r.turn == target_turn,
                        PreparedRow::BackgroundTaskGroup(r) => r.turn == target_turn,
                        _ => false,
                    })
                })
        });

        let Some(row_index) = resolved_row_index else {
            return false;
        };

        self.pinned_jump_turn = None;
        self.scrolling_to_bottom = false;

        self.list_state.scroll_to_smooth(ListOffset {
            item_ix: row_index,
            offset_in_item: px(0.0),
        });

        cx.notify();

        true
    }

    pub fn scroll_by_wheel(&mut self, delta: ScrollDelta, cx: &mut Context<Self>) {
        self.pinned_jump_turn = None;
        self.scrolling_to_bottom = false;

        let pixel_delta = delta.pixel_delta(px(20.0));

        self.list_state.scroll_by(-pixel_delta.y);

        cx.notify();
    }

    pub fn reset_render_count(&self) {
        self.render_count.set(0);
    }

    pub fn set_workspace_root(&mut self, root: Option<SharedString>) {
        self.workspace_root = root;
    }

    pub fn set_fork_info(&mut self, fork_info: Option<ForkBannerInfo>, cx: &mut Context<Self>) {
        if self.fork_info == fork_info {
            return;
        }

        self.fork_info = fork_info;

        let update = self.reconcile_rows_and_schedule(false, cx);

        self.apply_list_update(update, false);
        self.rebuild_minimap_turns(cx);

        cx.notify();
    }
}

impl Render for ChatView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.set(self.render_count.get() + 1);

        if !self.stream_fade_items.is_empty() {
            self.prune_expired_stream_fades(cx.background_executor().now());
        }

        if self.pending_vsync_flush
            && self.window_visible
            && (self.deferred_rows_dirty || self.deferred_minimap_dirty)
        {
            self.flush_deferred_stream_updates_impl(true, cx);
        }

        self.schedule_find_index_if_stale(false, cx);

        let has_plan_card = self.inline_plan_row_index().is_some();
        let track_subagents = !self.compact_subagent_mode && self.has_active_subagents();

        if !has_plan_card && self.plan_docked {
            let weak_self = cx.weak_entity();

            cx.defer(move |cx| {
                let _ = weak_self.update(cx, |this, cx| {
                    this.set_plan_docked(false, cx);
                });
            });
        }

        if !track_subagents && self.subagents_docked {
            let weak_self = cx.weak_entity();

            cx.defer(move |cx| {
                let _ = weak_self.update(cx, |this, cx| {
                    this.set_subagents_docked(false, cx);
                });
            });
        }

        let theme = cx.theme();
        let entity = cx.entity();

        if self.grouper.is_empty() && !self.loading_older_history {
            let selector_chat_id = self.chat_id.clone();

            let mut empty = div()
                .id("chat-view-empty")
                .debug_selector(move || format!("chat-view:{}", selector_chat_id.as_str()))
                .relative()
                .flex()
                .flex_col()
                .size_full()
                .px(px(24.0))
                .on_mouse_down(MouseButton::Left, |_, window, _| {
                    window.prevent_default();
                })
                .on_click(cx.listener(|_this, _event: &ClickEvent, _window, cx| {
                    cx.emit(ChatViewEvent::FocusComposer);
                }));

            if let Some(fork_info) = &self.fork_info {
                let mut banner_col = div().w_full().mx_auto().pt(px(12.0));

                if let Some(max_w) = chat_max_width_px(self.chat_width) {
                    banner_col = banner_col.max_w(px(max_w));
                }

                empty = empty.child(banner_col.child(render_fork_banner(fork_info, entity, cx)));
            }

            if !self.suppress_empty_hint {
                empty = empty.child(
                    div().flex_1().flex().items_center().justify_center().child(
                        div()
                            .text_size(px(13.5))
                            .text_color(theme.fg_muted)
                            .child(tr!(
                                cx,
                                "chat.empty_prompt_hint",
                                workspace = self.workspace_name.as_ref()
                            )),
                    ),
                );
            }

            if let Some(find_bar) = self.render_find_bar_overlay(cx) {
                empty = empty.child(find_bar);
            }

            return empty.into_any_element();
        }

        let list_entity = entity.clone();
        let frame_now_ms = now_ms();

        let transcript_list = list(self.list_state.clone(), move |ix, _window, cx| {
            let mut pending_highlights = Vec::new();
            let mut pending_images = Vec::new();
            let mut pending_mermaid = Vec::new();
            let mut pending_math = Vec::new();

            let element = list_entity.read(cx).render_row(
                ix,
                frame_now_ms,
                list_entity.clone(),
                &mut pending_highlights,
                &mut pending_images,
                &mut pending_mermaid,
                &mut pending_math,
                cx,
            );

            if !pending_highlights.is_empty() {
                dispatch_highlight_requests(pending_highlights, list_entity.downgrade(), cx);
            }

            if !pending_images.is_empty() {
                let loader = list_entity.read(cx).image_loader.clone();

                dispatch_image_requests(pending_images, loader, list_entity.downgrade(), cx);
            }

            if !pending_mermaid.is_empty() {
                dispatch_mermaid_requests(pending_mermaid, list_entity.downgrade(), cx);
            }

            if !pending_math.is_empty() {
                dispatch_math_requests(pending_math, list_entity.downgrade(), cx);
            }

            element
        })
        .size_full()
        .pt(px(LIST_PADDING_TOP_PX))
        .pb(px(LIST_PADDING_BOTTOM_PX));

        let selector_chat_id = self.chat_id.clone();

        let mut container = div()
            .id("chat-view-container")
            .debug_selector(move || format!("chat-view:{}", selector_chat_id.as_str()))
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .overflow_hidden()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.handle_mouse_down(event, window, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.handle_right_mouse_down(event, window, cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                this.handle_mouse_move(event, window, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, window, cx| {
                    this.handle_mouse_up(event, window, cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, window, cx| {
                    this.handle_mouse_up_out(event, window, cx);
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                if this.handle_find_shortcut_key(event, cx) {
                    cx.stop_propagation();

                    return;
                }

                this.handle_key_down(event, cx);
            }))
            .on_scroll(cx.listener(|this, _event: &ScrollEvent, _window, cx| {
                this.scrolling_to_bottom = false;

                this.clear_pinned_jump();
                this.clear_find_pending_center();
                this.dismiss_floating_menus(cx);
            }))
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                if !*hovered {
                    this.clear_hovered_message_row(cx);
                }
            }));

        if let Some(family) = theme.prose_font_family.clone() {
            container = container.font_family(family);
        }

        let track_minimap = self.minimap_turns.len() >= MINIMAP_MIN_TURNS;

        {
            let reset_probe = Rc::clone(&self.frame_probe);
            let reset_selection = Rc::clone(&self.selection_registry);
            let reset_find_rect = Rc::clone(&self.find.active_rect);

            container = container.child(
                canvas(
                    move |_bounds, _window, _cx| {
                        reset_selection.borrow_mut().clear();
                        reset_find_rect.set(None);

                        let mut probe = reset_probe.borrow_mut();

                        if has_plan_card {
                            probe.plan_card_bounds = None;
                        }

                        if track_subagents {
                            probe.active_subagent_bounds.clear();
                        }

                        if track_minimap {
                            probe.row_bounds.clear();
                        }
                    },
                    |_bounds, _state, _window, _cx| {},
                )
                .absolute()
                .size_0(),
            );
        }

        container = container.child(transcript_list);

        {
            let read_probe = Rc::clone(&self.frame_probe);
            let read_find_rect = Rc::clone(&self.find.active_rect);
            let find_pending_center = self.find.pending_center;
            let list_handle = self.list_state.clone();
            let weak_probe = cx.weak_entity();

            container = container.child(
                canvas(
                    move |viewport_bounds, _window, cx| {
                        if find_pending_center
                            && let Some(match_rect) = read_find_rect.get()
                            && let Some(entity) = weak_probe.upgrade()
                        {
                            cx.defer(move |cx| {
                                entity.update(cx, |this, cx| {
                                    this.complete_find_center(match_rect, viewport_bounds, cx);
                                });
                            });
                        }

                        read_probe.borrow_mut().viewport_bounds = viewport_bounds;

                        if viewport_bounds.size.height <= px(0.0) {
                            return;
                        }

                        let Some(entity) = weak_probe.upgrade() else {
                            return;
                        };

                        // Reconcile jump-to-bottom after list layout so paths that bypass
                        // `scroll_handler` (scrollbar drags, smooth-scroll arrival, resize, or
                        // collapsing disclosures) never strand the button while at the bottom.
                        {
                            let raw_show_button = compute_show_scroll_to_bottom(&list_handle);
                            let scrollbar_dragging = list_handle.is_scrollbar_dragging();

                            let scroll_top_px =
                                -f32::from(list_handle.scroll_px_offset_for_scrollbar().y);

                            let next_top_fade = scroll_top_px > 2.0;

                            let (prev_show_button, scrolling_to_bottom, prev_top_fade) = {
                                let view = entity.read(cx);

                                (
                                    view.show_scroll_to_bottom,
                                    view.scrolling_to_bottom,
                                    view.show_top_fade,
                                )
                            };

                            let clear_scrolling_flag =
                                scrolling_to_bottom && (!raw_show_button || scrollbar_dragging);

                            let next_scrolling = scrolling_to_bottom && !clear_scrolling_flag;
                            let next_show_button = raw_show_button && !next_scrolling;

                            if prev_show_button != next_show_button
                                || clear_scrolling_flag
                                || prev_top_fade != next_top_fade
                            {
                                let entity_scroll = entity.clone();

                                cx.defer(move |cx| {
                                    entity_scroll.update(cx, |this, cx| {
                                        if this.reconcile_scroll_chrome(
                                            raw_show_button,
                                            scrollbar_dragging,
                                            scroll_top_px,
                                        ) {
                                            cx.notify();
                                        }
                                    });
                                });
                            }
                        }

                        let probe = read_probe.borrow();

                        if has_plan_card {
                            let visible = probe.plan_card_bounds.is_some_and(|card_bounds| {
                                card_bounds.bottom() > viewport_bounds.top()
                                    && card_bounds.top() < viewport_bounds.bottom()
                            });

                            let next_docked = !visible;

                            if entity.read(cx).is_plan_docked() != next_docked {
                                let entity_plan = entity.clone();

                                cx.defer(move |cx| {
                                    entity_plan.update(cx, |this, cx| {
                                        this.set_plan_docked(next_docked, cx);
                                    });
                                });
                            }
                        }

                        if track_subagents {
                            let any_visible =
                                probe.active_subagent_bounds.iter().any(|card_bounds| {
                                    card_bounds.bottom() > viewport_bounds.top()
                                        && card_bounds.top() < viewport_bounds.bottom()
                                });

                            let next_docked = !any_visible;

                            if entity.read(cx).is_subagents_docked() != next_docked {
                                let entity_sub = entity.clone();

                                cx.defer(move |cx| {
                                    entity_sub.update(cx, |this, cx| {
                                        this.set_subagents_docked(next_docked, cx);
                                    });
                                });
                            }
                        }

                        if track_minimap {
                            let (
                                turns,
                                chat_width,
                                has_more_history,
                                pinned_jump_turn,
                                prev_active,
                                prev_gutter,
                                prev_height,
                            ) = {
                                let view = entity.read(cx);

                                (
                                    Rc::clone(&view.minimap_turns),
                                    view.chat_width,
                                    view.has_more_history(),
                                    view.pinned_jump_turn,
                                    view.active_turn_index,
                                    view.minimap_left_gutter_px,
                                    view.minimap_viewport_height_px,
                                )
                            };

                            let viewport_w = f32::from(viewport_bounds.size.width);
                            let viewport_h = f32::from(viewport_bounds.size.height);

                            let content_w = match chat_max_width_px(chat_width) {
                                Some(max_w) => (viewport_w - 48.0).clamp(0.0, max_w),
                                None => (viewport_w - 48.0).max(0.0),
                            };

                            let left_gutter_px = ((viewport_w - content_w) * 0.5).max(0.0);

                            let scroll_top_px =
                                -f32::from(list_handle.scroll_px_offset_for_scrollbar().y);

                            let max_scroll_px = f32::from(list_handle.max_offset_for_scrollbar().y);
                            let is_following_tail = list_handle.is_following_tail();

                            let next_active = resolve_active_turn_index(&ActiveTurnQuery {
                                turns: &turns,
                                prepainted_rows: &probe.row_bounds,
                                viewport_top: f32::from(viewport_bounds.top()),
                                viewport_bottom: f32::from(viewport_bounds.bottom()),
                                scroll_top_px,
                                max_scroll_px,
                                is_following_tail,
                                has_more_history,
                                pinned_jump_turn,
                            });

                            if prev_active != next_active
                                || (prev_gutter - left_gutter_px).abs() >= 1.0
                                || (prev_height - viewport_h).abs() >= 1.0
                            {
                                cx.defer(move |cx| {
                                    entity.update(cx, |this, cx| {
                                        this.apply_minimap_probe(
                                            next_active,
                                            left_gutter_px,
                                            viewport_h,
                                            cx,
                                        );
                                    });
                                });
                            }
                        }
                    },
                    |_bounds, _state, _window, _cx| {},
                )
                .absolute()
                .inset_0(),
            );
        }

        if self.show_top_fade && !self.grouper.is_empty() {
            container = container.child(EdgeFadeMask::top(theme.bg_canvas, px(28.0)));
        }

        if !self.grouper.is_empty() {
            container = container.child(EdgeFadeMask::bottom(theme.bg_canvas, px(36.0)));
        }

        if let Some(sb_view) = self.external_scrollbar_view {
            let list_for_sb = self.list_state.clone();
            let last_sb = Rc::clone(&self.last_scrollbar_sync);

            container = container.child(
                canvas(
                    move |_bounds, _window, cx| {
                        let sample = (
                            f32::from(list_for_sb.scroll_px_offset_for_scrollbar().y).to_bits(),
                            f32::from(list_for_sb.max_offset_for_scrollbar().y).to_bits(),
                        );

                        if last_sb.get() != sample {
                            last_sb.set(sample);

                            cx.defer(move |cx| {
                                cx.notify(sb_view);
                            });
                        }
                    },
                    |_bounds, _state, _window, _cx| {},
                )
                .absolute()
                .size(px(0.0)),
            );
        } else {
            container = container.child(
                Scrollbar::for_list(self.list_state.clone())
                    .list_vertical_padding(px(LIST_VERTICAL_PADDING_PX))
                    .auto_hide(Scrollbar::DEFAULT_AUTO_HIDE_DELAY),
            );
        }

        if self.loading_older_history {
            container = container.child(
                div()
                    .absolute()
                    .top(px(10.0))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .px(px(10.0))
                            .py(px(4.0))
                            .rounded_full()
                            .border_1()
                            .border_color(theme.border_subtle)
                            .bg(theme.bg_panel)
                            .shadow(theme.shadow_pill.clone())
                            .text_size(px(11.5))
                            .text_color(theme.fg_muted)
                            .child(Spinner::new().size(px(12.0)).color(theme.fg_muted))
                            .child(tr!(cx, "chat.loading_history")),
                    ),
            );
        }

        if self.show_scroll_to_bottom {
            container = container.child(
                FloatingScrollPill::new("chat-scroll-to-bottom", tr!(cx, "chat.scroll_to_bottom"))
                    .debug_selector(|| "chat-scroll-to-bottom".to_string())
                    .on_click(cx.listener(|this, _event: &ClickEvent, _window, cx| {
                        this.scroll_to_bottom(cx);

                        cx.emit(ChatViewEvent::FocusComposer);
                    })),
            );
        }

        if let Some(find_bar) = self.render_find_bar_overlay(cx) {
            container = container.child(find_bar);
        }

        let expected_popup_epoch = self.popup_menu_epoch;

        match &self.popup_menu {
            Some(TranscriptPopupMenu::SelectionContext(menu_pos)) => {
                if let Some(selection) = &self.selection
                    && !selection.is_collapsed()
                {
                    let (has_text, detected, in_shell_block) =
                        self.resolve_selection_meta(selection);

                    if has_text {
                        let (detected, callbacks) =
                            self.build_selection_menu_payload(detected, in_shell_block, cx);

                        let entity_dismiss = cx.entity().clone();

                        let on_dismiss = Rc::new(move |_window: &mut Window, cx: &mut App| {
                            entity_dismiss.update(cx, |this, cx| {
                                this.dismiss_popup_menu_if_epoch(expected_popup_epoch, cx);
                            });
                        });

                        container = container.child(render_selection_context_menu(
                            *menu_pos,
                            expected_popup_epoch,
                            detected.as_ref(),
                            callbacks,
                            on_dismiss,
                            cx,
                        ));
                    }
                }
            }
            Some(TranscriptPopupMenu::Link(link_state)) => {
                let entity_open = cx.entity().clone();
                let entity_copy = cx.entity().clone();
                let entity_dismiss = cx.entity().clone();

                let open_target = link_state.target.clone();

                let primary_copy_text = match &link_state.target {
                    DetectedTarget::LocalFile { file_path, .. } => {
                        self.resolve_full_path(file_path.as_ref())
                    }
                    DetectedTarget::ExternalUrl { url, .. } => url.clone(),
                };

                let on_preview_image = match &link_state.target {
                    DetectedTarget::LocalFile { raw, file_path, .. } => {
                        let gallery_item = resolve_local_image_gallery_item(
                            raw.as_ref(),
                            self.workspace_root.as_deref(),
                            None,
                        )
                        .or_else(|| {
                            resolve_local_image_gallery_item(
                                file_path.as_ref(),
                                self.workspace_root.as_deref(),
                                None,
                            )
                        });

                        gallery_item.map(|item| {
                            let entity_preview = cx.entity().clone();

                            Rc::new(move |_window: &mut Window, cx: &mut App| {
                                let request = ImageLightboxRequest {
                                    images: vec![item.clone()],
                                    initial_index: 0,
                                };

                                entity_preview.update(cx, |this, cx| {
                                    this.dismiss_floating_menus(cx);

                                    cx.emit(ChatViewEvent::OpenImageLightbox(request));
                                });
                            }) as Rc<dyn Fn(&mut Window, &mut App)>
                        })
                    }
                    DetectedTarget::ExternalUrl { .. } => None,
                };

                let on_reveal = match &link_state.target {
                    DetectedTarget::LocalFile { file_path, .. } => {
                        let entity_rev = cx.entity().clone();
                        let path = file_path.clone();

                        Some(Rc::new(move |_window: &mut Window, cx: &mut App| {
                            let path = path.clone();

                            entity_rev.update(cx, |this, cx| {
                                this.dismiss_floating_menus(cx);

                                cx.emit(ChatViewEvent::RevealFile(path));
                            });
                        })
                            as Rc<dyn Fn(&mut Window, &mut App)>)
                    }
                    DetectedTarget::ExternalUrl { .. } => None,
                };

                let on_add_reference = match &link_state.target {
                    DetectedTarget::LocalFile { file_path, .. } => {
                        let entity_ref = cx.entity().clone();
                        let path = file_path.clone();

                        Some(Rc::new(move |_window: &mut Window, cx: &mut App| {
                            let path = path.clone();

                            entity_ref.update(cx, |this, cx| {
                                this.dismiss_floating_menus(cx);

                                cx.emit(ChatViewEvent::AddFileReference(path));
                            });
                        })
                            as Rc<dyn Fn(&mut Window, &mut App)>)
                    }
                    DetectedTarget::ExternalUrl { .. } => None,
                };

                let on_copy_relative = link_state.relative_path.as_ref().map(|rel| {
                    let entity_rel = cx.entity().clone();
                    let rel = rel.clone();

                    Rc::new(move |_window: &mut Window, cx: &mut App| {
                        let rel = rel.clone();

                        entity_rel.update(cx, |this, cx| {
                            this.dismiss_floating_menus(cx);

                            cx.emit(ChatViewEvent::CopyText(rel));
                        });
                    }) as Rc<dyn Fn(&mut Window, &mut App)>
                });

                let callbacks = LinkMenuCallbacks {
                    on_open_default: Rc::new(move |_window, cx| {
                        let target = open_target.clone();

                        entity_open.update(cx, |this, cx| {
                            this.dismiss_floating_menus(cx);
                            this.open_detected_target(&target, cx);
                        });
                    }),
                    on_preview_image,
                    on_reveal,
                    on_add_reference,
                    on_copy_primary: Rc::new(move |_window, cx| {
                        let text = primary_copy_text.clone();

                        entity_copy.update(cx, |this, cx| {
                            this.dismiss_floating_menus(cx);

                            cx.emit(ChatViewEvent::CopyText(text));
                        });
                    }),
                    on_copy_relative,
                    on_dismiss: Rc::new(move |_window, cx| {
                        entity_dismiss.update(cx, |this, cx| {
                            this.dismiss_popup_menu_if_epoch(expected_popup_epoch, cx);
                        });
                    }),
                };

                let viewport_bounds = self.frame_probe.borrow().viewport_bounds;

                container =
                    container.child(render_link_menu(link_state, viewport_bounds, callbacks, cx));
            }
            Some(TranscriptPopupMenu::ImageContext(img_state)) => {
                if let Some(active_item) = img_state
                    .gallery
                    .images
                    .get(img_state.gallery.initial_index)
                {
                    let gallery_for_view = img_state.gallery.clone();
                    let entity_view = cx.entity().clone();

                    let source_for_copy = active_item.source.clone();
                    let entity_copy = cx.entity().clone();

                    let item_for_save = active_item.clone();
                    let entity_save = cx.entity().clone();

                    let (on_copy_path, on_copy_relative_path, on_open_file, on_reveal_file) =
                        match &active_item.source {
                            ImageSourceRef::LocalFile { path } => {
                                let full_path = self.resolve_full_path(path.as_ref());
                                let entity_cp = cx.entity().clone();

                                let copy_path: SelectionMenuAction = Rc::new(move |_window, cx| {
                                    let text = full_path.clone();

                                    entity_cp.update(cx, |this, cx| {
                                        this.dismiss_floating_menus(cx);

                                        cx.emit(ChatViewEvent::CopyText(text));
                                    });
                                });

                                let copy_rel = img_state.relative_path.as_ref().map(|rel| {
                                    let entity_rel = cx.entity().clone();
                                    let rel = rel.clone();

                                    Rc::new(move |_window: &mut Window, cx: &mut App| {
                                        let text = rel.clone();

                                        entity_rel.update(cx, |this, cx| {
                                            this.dismiss_floating_menus(cx);

                                            cx.emit(ChatViewEvent::CopyText(text));
                                        });
                                    }) as SelectionMenuAction
                                });

                                let entity_open = cx.entity().clone();
                                let open_path = path.clone();

                                let open_file: SelectionMenuAction = Rc::new(move |_window, cx| {
                                    let target = open_path.clone();

                                    entity_open.update(cx, |this, cx| {
                                        this.dismiss_floating_menus(cx);

                                        cx.emit(ChatViewEvent::OpenFile(target));
                                    });
                                });

                                let entity_rev = cx.entity().clone();
                                let reveal_path = path.clone();

                                let reveal_file: SelectionMenuAction =
                                    Rc::new(move |_window, cx| {
                                        let target = reveal_path.clone();

                                        entity_rev.update(cx, |this, cx| {
                                            this.dismiss_floating_menus(cx);

                                            cx.emit(ChatViewEvent::RevealFile(target));
                                        });
                                    });

                                (
                                    Some(copy_path),
                                    copy_rel,
                                    Some(open_file),
                                    Some(reveal_file),
                                )
                            }
                            _ => (None, None, None, None),
                        };

                    let (on_copy_url, on_open_url) = match &active_item.source {
                        ImageSourceRef::RemoteUrl { url } => {
                            let entity_cu = cx.entity().clone();
                            let copy_u = url.clone();

                            let copy_url: SelectionMenuAction = Rc::new(move |_window, cx| {
                                let text = copy_u.clone();

                                entity_cu.update(cx, |this, cx| {
                                    this.dismiss_floating_menus(cx);

                                    cx.emit(ChatViewEvent::CopyText(text));
                                });
                            });

                            let entity_ou = cx.entity().clone();
                            let open_u = url.clone();

                            let open_url: SelectionMenuAction = Rc::new(move |_window, cx| {
                                let target = open_u.clone();

                                entity_ou.update(cx, |this, cx| {
                                    this.dismiss_floating_menus(cx);

                                    cx.emit(ChatViewEvent::OpenUrl(target));
                                });
                            });

                            (Some(copy_url), Some(open_url))
                        }
                        _ => (None, None),
                    };

                    let entity_dismiss = cx.entity().clone();

                    let callbacks = ImageContextMenuCallbacks {
                        on_view_lightbox: Rc::new(move |_window, cx| {
                            let req = gallery_for_view.clone();

                            entity_view.update(cx, |this, cx| {
                                this.dismiss_floating_menus(cx);

                                cx.emit(ChatViewEvent::OpenImageLightbox(req));
                            });
                        }),
                        on_copy_image: Rc::new(move |_window, cx| {
                            let src = source_for_copy.clone();

                            entity_copy.update(cx, |this, cx| {
                                this.dismiss_floating_menus(cx);
                                this.copy_image_from_context_menu(src, cx);
                            });
                        }),
                        on_save_image: Rc::new(move |_window, cx| {
                            let item = item_for_save.clone();

                            entity_save.update(cx, |this, cx| {
                                this.dismiss_floating_menus(cx);
                                this.save_image_from_context_menu(item, cx);
                            });
                        }),
                        on_copy_path,
                        on_copy_relative_path,
                        on_open_file,
                        on_reveal_file,
                        on_copy_url,
                        on_open_url,
                        on_dismiss: Rc::new(move |_window, cx| {
                            entity_dismiss.update(cx, |this, cx| {
                                this.dismiss_popup_menu_if_epoch(expected_popup_epoch, cx);
                            });
                        }),
                    };

                    container = container.child(render_image_context_menu(
                        img_state.position,
                        expected_popup_epoch,
                        callbacks,
                        cx,
                    ));
                }
            }
            None if self.selection_menu_open => {
                if let Some(selection) = &self.selection
                    && !selection.is_collapsed()
                {
                    let (has_text, detected, in_shell_block) =
                        self.resolve_selection_meta(selection);

                    if has_text
                        && let Some(anchor_bounds) = self
                            .selection_registry
                            .borrow()
                            .selection_anchor_bounds(selection)
                    {
                        let (detected, callbacks) =
                            self.build_selection_menu_payload(detected, in_shell_block, cx);

                        let viewport_bounds = self.frame_probe.borrow().viewport_bounds;

                        container = container.child(render_selection_menu(
                            anchor_bounds,
                            viewport_bounds,
                            detected.as_ref(),
                            callbacks,
                            cx,
                        ));
                    }
                }
            }
            None => {}
        }

        container.into_any_element()
    }
}

fn latest_message_action_index(rows: &[Rc<PreparedRow>]) -> Option<usize> {
    for (idx, row) in rows.iter().enumerate().rev() {
        match row.as_ref() {
            PreparedRow::TurnFooter(_) => return Some(idx),
            PreparedRow::UserMessage(_)
            | PreparedRow::AssistantMarkdown(_)
            | PreparedRow::WorkGroup(_) => return None,
            PreparedRow::ForkBanner(_)
            | PreparedRow::ForkBoundary(_)
            | PreparedRow::PlanCard(_)
            | PreparedRow::PlanChip(_)
            | PreparedRow::TurnInterrupted(_)
            | PreparedRow::Notice(_)
            | PreparedRow::QuestionAnswer(_)
            | PreparedRow::SubagentGroup(_)
            | PreparedRow::BackgroundTaskGroup(_)
            | PreparedRow::Artifact(_)
            | PreparedRow::PendingStatus(_) => continue,
        }
    }

    None
}

fn compute_show_scroll_to_bottom(list_handle: &ListState) -> bool {
    if list_handle.item_count() == 0 || list_handle.is_following_tail() {
        return false;
    }

    if list_handle.is_scrolled_to_end().unwrap_or(true) {
        return false;
    }

    let max_scroll_px = f32::from(list_handle.max_offset_for_scrollbar().y);

    // Avoid showing a jump-to-bottom button when all message rows already fit in the viewport.
    if max_scroll_px <= 0.5 {
        return false;
    }

    let scroll_top_px = -f32::from(list_handle.scroll_px_offset_for_scrollbar().y);
    let scroll_max_with_padding = max_scroll_px + LIST_VERTICAL_PADDING_PX;

    scroll_max_with_padding - scroll_top_px > SCROLL_TO_BOTTOM_THRESHOLD_PX
}

fn chat_max_width_px(chat_width: ChatWidthPreference) -> Option<f32> {
    chat_width.max_width_px().map(|w| w as f32)
}

fn now_ms() -> u64 {
    nmd_base::now_ms()
}
