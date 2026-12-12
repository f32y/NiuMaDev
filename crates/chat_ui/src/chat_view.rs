//! Virtualized conversation transcript pane backed by a single GPUI `ListState`.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui::{
    AnyElement, AnyWindowHandle, App, Bounds, ClickEvent, Context, Entity, EventEmitter,
    FocusHandle, Focusable, FollowMode, FontWeight, InteractiveElement, IntoElement, KeyDownEvent,
    ListAlignment, ListOffset, ListState, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, Point, Render, ScrollDelta, ScrollEvent, SharedString,
    StatefulInteractiveElement, Styled, StyledText, Subscription, Task, WeakEntity, Window, canvas,
    div, list, px,
};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::{
    BlobRef, ChatPatch, ChatPhase, ChatSnapshot, ChatTurnMetrics, FileReference, NoticeKind,
    NoticeLevel, OutlineEntry, QuestionAnswerOutcome, RewindCapabilities, TranscriptItem,
    UserMessageItem, ViewCursor, ViewOp, ViewSlotPatch, ViewSlots, derive_last_chat_activity_at_ms,
    format_assistant_reply_preview, transcript_item_activity_at_ms,
};
use nmd_protocol::id::{BackgroundTaskId, ChatId, SubagentId, TranscriptItemId};
use nmd_protocol::path::{is_local_absolute_path, normalize_local_path, relative_path_within_root};
use nmd_protocol::state::{
    CHAT_WIDTH_COMFORTABLE_PX, CHAT_WIDTH_WIDE_PX, ChatWidthPreference, FrameRateLimit,
};
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, EdgeFadeMask, Icon, IconName, Scrollbar, ShimmerText,
    Spinner, SurfaceRim, Theme, blend_hsla,
};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use crate::artifact_card::{
    ArtifactActionHandler, ArtifactCardVariant, PlanArtifactCard, PlanArtifactCardData,
};
use crate::background_task_card::{
    BackgroundTaskCardRenderContext, render_background_task_group_row,
};
use crate::diff_summary::{
    INITIAL_VISIBLE_DIFF_FILES, TurnFooterRenderContext, render_turn_footer,
};
use crate::grouper::{
    ForkBannerInfo, GrouperUpdate, NoticeRow, PendingStatusInput, PreparedRow, QuestionAnswerRow,
    TranscriptGrouper, TurnInterruptedRow, format_elapsed_duration,
};
use crate::highlight::{HighlightRequest, dispatch_highlight_requests};
use crate::image_cache::{
    ImageByteLoader, ImageDecodeRequest, ImageGalleryItem, ImageLightboxRequest, ImageOpenHandler,
    dispatch_image_requests, render_inline_image_gallery, resolve_local_image_gallery_item,
};
use crate::markdown::{MarkdownPendingRequests, MarkdownRenderContext, render_markdown_block_iter};
use crate::mermaid::{MermaidLightboxRequest, MermaidRenderRequest, dispatch_mermaid_requests};
use crate::minimap::{
    ActiveTurnQuery, MINIMAP_MIN_TURNS, MinimapSyncState, MinimapTurn, derive_loaded_minimap_turns,
    merge_outline_with_loaded_turns, resolve_active_turn_index,
};
use crate::plan_card::{render_plan_card, render_standalone_plan_chip};
use crate::selection::{
    DetectedTarget, SelectionRegistry, SelectionRenderContext, TranscriptSelection,
    classify_markdown_href, compute_range_rects, detect_target_from_selection,
    extract_selected_text,
};
use crate::selection_menu::{
    LinkMenuCallbacks, LinkMenuState, SelectionMenuCallbacks, render_link_menu,
    render_selection_context_menu, render_selection_menu,
};
use crate::stream_fade::{STREAM_FADE_SETTLE_GRACE_MS, StreamFadeItemState, StreamFadeLookup};
use crate::subagent_card::{SubagentCardRenderContext, render_subagent_group_row};
use crate::user_bubble::{UserBubbleRenderContext, render_user_bubble};
use crate::work_group::{WorkGroupRenderContext, render_work_group};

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
    SendToTerminal(SharedString),
    AddFileReference(SharedString),
    OpenUrl(SharedString),
    OpenFile(SharedString),
    RevealFile(SharedString),
    OpenImageLightbox(ImageLightboxRequest),
    OpenMermaidLightbox(MermaidLightboxRequest),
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
    SlotsChanged {
        chat_id: ChatId,
        phase_changed: bool,
        title_changed: bool,
        composer_slots_changed: bool,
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

/// Cached selection text & smart detection snapshot reused across renders while selection and rows
/// are unchanged.
struct CachedSelectionSnapshot {
    selection: TranscriptSelection,
    rows_generation: u64,
    selected_text: SharedString,
    detected: Option<DetectedTarget>,
    in_shell_block: bool,
}

type SharedStringHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;
type TurnHandler = Rc<dyn Fn(u32, &mut Window, &mut App)>;
type SubagentIdHandler = Rc<dyn Fn(SubagentId, &mut Window, &mut App)>;
type BackgroundTaskIdHandler = Rc<dyn Fn(BackgroundTaskId, &mut Window, &mut App)>;
type BackgroundTaskToggleHandler =
    Rc<dyn Fn(SharedString, SharedString, BackgroundTaskId, bool, &mut Window, &mut App)>;
type MermaidOpenHandler = Rc<dyn Fn(MermaidLightboxRequest, &mut Window, &mut App)>;

/// Reusable row callbacks constructed once in `ChatView::new` using `WeakEntity<ChatView>`,
/// eliminating dozens of per-row closure heap allocations on every transcript render frame.
struct ChatRowCallbacks {
    on_copy_text: SharedStringHandler,
    on_open_image: ImageOpenHandler,
    on_open_mermaid: MermaidOpenHandler,
    on_open_url: SharedStringHandler,
    on_open_file: SharedStringHandler,
    on_reveal_file: SharedStringHandler,
    on_toggle_code_expand: SharedStringHandler,
    on_toggle_mermaid_code: SharedStringHandler,
    on_toggle_plan_chip: SharedStringHandler,
    on_toggle_work_group: SharedStringHandler,
    on_toggle_semantic_group: SharedStringHandler,
    on_toggle_tool_step: SharedStringHandler,
    on_toggle_diff_body: SharedStringHandler,
    on_toggle_diff_footer: SharedStringHandler,
    on_review_diff_footer: SharedStringHandler,
    on_show_all_diff_files: SharedStringHandler,
    on_toggle_diff_file: SharedStringHandler,
    on_fork_turn: TurnHandler,
    on_toggle_subagent_group: SharedStringHandler,
    on_toggle_subagent_card: SharedStringHandler,
    on_open_subagent: SubagentIdHandler,
    on_stop_subagent: SubagentIdHandler,
    on_toggle_background_task_entry: BackgroundTaskToggleHandler,
    on_open_background_task: BackgroundTaskIdHandler,
    on_stop_background_task: BackgroundTaskIdHandler,
}

impl ChatRowCallbacks {
    fn new(weak: WeakEntity<ChatView>) -> Self {
        let on_copy_text = {
            let weak = weak.clone();
            Rc::new(move |text, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |_this, cx| cx.emit(ChatViewEvent::CopyText(text)));
            })
        };

        let on_open_image: ImageOpenHandler = {
            let weak = weak.clone();
            Rc::new(move |request, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |_this, cx| {
                    cx.emit(ChatViewEvent::OpenImageLightbox(request));
                });
            })
        };

        let on_open_mermaid: MermaidOpenHandler = {
            let weak = weak.clone();
            Rc::new(move |request, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |_this, cx| {
                    cx.emit(ChatViewEvent::OpenMermaidLightbox(request));
                });
            })
        };

        let on_open_url = {
            let weak = weak.clone();
            Rc::new(move |url, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |_this, cx| cx.emit(ChatViewEvent::OpenUrl(url)));
            })
        };

        let on_open_file = {
            let weak = weak.clone();
            Rc::new(move |path, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |_this, cx| cx.emit(ChatViewEvent::OpenFile(path)));
            })
        };

        let on_reveal_file = {
            let weak = weak.clone();
            Rc::new(move |path, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |_this, cx| cx.emit(ChatViewEvent::RevealFile(path)));
            })
        };

        let on_toggle_code_expand = {
            let weak = weak.clone();
            Rc::new(move |block_key, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.toggle_code_block(block_key, cx));
            })
        };

        let on_toggle_mermaid_code = {
            let weak = weak.clone();
            Rc::new(move |block_key, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.toggle_mermaid_code(block_key, cx));
            })
        };

        let on_toggle_plan_chip = {
            let weak = weak.clone();
            Rc::new(move |key, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.toggle_plan_chip(key, cx));
            })
        };

        let on_toggle_work_group = {
            let weak = weak.clone();
            Rc::new(move |key, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.toggle_work_group(key, cx));
            })
        };

        let on_toggle_semantic_group = {
            let weak = weak.clone();
            Rc::new(move |id, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.toggle_semantic_group(id, cx));
            })
        };

        let on_toggle_tool_step = {
            let weak = weak.clone();
            Rc::new(move |id, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.toggle_tool_step(id, cx));
            })
        };

        let on_toggle_diff_body = {
            let weak = weak.clone();
            Rc::new(move |key, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.toggle_diff_body(key, cx));
            })
        };

        let on_toggle_diff_footer = {
            let weak = weak.clone();
            Rc::new(move |key, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.toggle_diff_footer(key, cx));
            })
        };

        let on_review_diff_footer = {
            let weak = weak.clone();
            Rc::new(move |key, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.review_diff_footer(key, cx));
            })
        };

        let on_show_all_diff_files = {
            let weak = weak.clone();
            Rc::new(move |key, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.show_all_diff_files(key, cx));
            })
        };

        let on_toggle_diff_file = {
            let weak = weak.clone();
            Rc::new(move |file_key, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.toggle_diff_file(file_key, cx));
            })
        };

        let on_fork_turn = {
            let weak = weak.clone();
            Rc::new(move |turn: u32, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| {
                    let preview = this.turn_reply_preview(turn);
                    let is_latest_turn = this.is_latest_turn(turn);

                    cx.emit(ChatViewEvent::ForkTurn {
                        chat_id: this.chat_id.clone(),
                        turn,
                        preview,
                        is_latest_turn,
                    });
                });
            })
        };

        let on_toggle_subagent_group = {
            let weak = weak.clone();
            Rc::new(move |key, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.toggle_subagent_group(key, cx));
            })
        };

        let on_toggle_subagent_card = {
            let weak = weak.clone();
            Rc::new(move |key, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.toggle_subagent_card(key, cx));
            })
        };

        let on_open_subagent = {
            let weak = weak.clone();
            Rc::new(move |subagent_id, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| {
                    cx.emit(ChatViewEvent::OpenSubagent {
                        chat_id: this.chat_id.clone(),
                        subagent_id,
                    });
                });
            })
        };

        let on_stop_subagent = {
            let weak = weak.clone();
            Rc::new(move |subagent_id, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| {
                    cx.emit(ChatViewEvent::StopSubagent {
                        chat_id: this.chat_id.clone(),
                        subagent_id,
                    });
                });
            })
        };

        let on_toggle_background_task_entry = {
            let weak = weak.clone();
            Rc::new(
                move |entry_key,
                      row_key,
                      task_id,
                      needs_lazy_load,
                      _window: &mut Window,
                      cx: &mut App| {
                    let _ = weak.update(cx, |this, cx| {
                        this.toggle_background_task_entry(
                            entry_key,
                            row_key,
                            task_id,
                            needs_lazy_load,
                            cx,
                        );
                    });
                },
            )
        };

        let on_open_background_task = {
            let weak = weak.clone();
            Rc::new(move |task_id, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| {
                    cx.emit(ChatViewEvent::OpenBackgroundTask {
                        chat_id: this.chat_id.clone(),
                        task_id,
                    });
                });
            })
        };

        let on_stop_background_task =
            Rc::new(move |task_id, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| {
                    cx.emit(ChatViewEvent::StopBackgroundTask {
                        chat_id: this.chat_id.clone(),
                        task_id,
                    });
                });
            });

        Self {
            on_copy_text,
            on_open_image,
            on_open_mermaid,
            on_open_url,
            on_open_file,
            on_reveal_file,
            on_toggle_code_expand,
            on_toggle_mermaid_code,
            on_toggle_plan_chip,
            on_toggle_work_group,
            on_toggle_semantic_group,
            on_toggle_tool_step,
            on_toggle_diff_body,
            on_toggle_diff_footer,
            on_review_diff_footer,
            on_show_all_diff_files,
            on_toggle_diff_file,
            on_fork_turn,
            on_toggle_subagent_group,
            on_toggle_subagent_card,
            on_open_subagent,
            on_stop_subagent,
            on_toggle_background_task_entry,
            on_open_background_task,
            on_stop_background_task,
        }
    }
}

/// Virtualized transcript view hosting one conversation's `ListState`, incremental `TranscriptGrouper`,
/// expansion toggles, scroll-to-bottom button, and top-proximity history pagination.
pub struct ChatView {
    chat_id: ChatId,
    workspace_name: SharedString,
    workspace_root: Option<SharedString>,
    image_loader: Option<ImageByteLoader>,
    focus_handle: FocusHandle,
    list_state: ListState,
    grouper: TranscriptGrouper,
    items: Vec<TranscriptItem>,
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
    expanded_work_groups: AnimatedDisclosureSet,
    expanded_plan_chips: AnimatedDisclosureSet,
    semantic_groups: AnimatedDisclosureSet,
    expanded_tool_steps: AnimatedDisclosureSet,
    expanded_subagent_groups: AnimatedDisclosureSet,
    expanded_subagent_cards: AnimatedDisclosureSet,
    expanded_background_tasks: AnimatedDisclosureSet,
    bg_task_outputs: HashMap<BackgroundTaskId, SharedString>,
    loading_bg_task_outputs: HashSet<BackgroundTaskId>,
    expanded_diff_footers: AnimatedDisclosureSet,
    expanded_diff_file_lists: HashSet<SharedString>,
    expanded_diff_files: AnimatedDisclosureSet,
    expanded_diff_bodies: HashSet<SharedString>,
    expanded_code_blocks: HashSet<SharedString>,
    mermaid_code_blocks: HashSet<SharedString>,
    stream_fade_items: HashMap<TranscriptItemId, StreamFadeItemState>,
    hovered_message_row: Option<(SharedString, MessageActionTarget)>,
    cached_row_index_by_key: FxHashMap<SharedString, usize>,
    cached_turns_with_footer: FxHashSet<u32>,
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
    minimap_turns: Arc<Vec<MinimapTurn>>,
    active_turn_index: Option<usize>,
    pinned_jump_turn: Option<usize>,
    minimap_left_gutter_px: f32,
    minimap_viewport_height_px: f32,
    frame_probe: Rc<RefCell<FrameLayoutProbe>>,
    row_callbacks: ChatRowCallbacks,
    selection: Option<TranscriptSelection>,
    cached_selection_snapshot: RefCell<Option<CachedSelectionSnapshot>>,
    dragging_selection: bool,
    drag_origin: Option<Point<Pixels>>,
    selection_menu_open: bool,
    selection_context_menu: Option<Point<Pixels>>,
    selection_context_menu_epoch: u64,
    link_menu: Option<LinkMenuState>,
    link_menu_epoch: u64,
    selection_registry: Rc<RefCell<SelectionRegistry>>,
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
    last_stream_reconcile_at: Option<Instant>,
    deferred_flush_task: Option<Task<()>>,
    pending_vsync_flush: bool,
    vsync_flush_generation: u64,
    reconcile_count: Cell<usize>,
    render_count: Cell<usize>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ChatViewEvent> for ChatView {}

impl Focusable for ChatView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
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
                    // an active subagent row is actually inside the visible range; when strictly
                    // outside `visible_range`, update the docked flag directly without re-rendering
                    // on every scroll tick across the rest of the transcript.
                    if let Some(plan_idx) = this.cached_inline_plan_row_index {
                        if visible_range.contains(&plan_idx) {
                            should_notify = true;
                        } else if !this.plan_docked {
                            this.set_plan_docked(true, cx);
                        }
                    }

                    if !this.compact_subagent_mode && this.has_active_subagents() {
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

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());
        let focus_handle = cx.focus_handle();
        let row_callbacks = ChatRowCallbacks::new(cx.weak_entity());

        Self {
            chat_id,
            workspace_name: workspace_name.into(),
            workspace_root: None,
            image_loader: None,
            focus_handle,
            list_state,
            grouper: TranscriptGrouper::new(),
            items: Vec::new(),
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
            expanded_work_groups: AnimatedDisclosureSet::new(),
            expanded_plan_chips: AnimatedDisclosureSet::new(),
            semantic_groups: AnimatedDisclosureSet::new(),
            expanded_tool_steps: AnimatedDisclosureSet::new(),
            expanded_subagent_groups: AnimatedDisclosureSet::new(),
            expanded_subagent_cards: AnimatedDisclosureSet::new(),
            expanded_background_tasks: AnimatedDisclosureSet::new(),
            bg_task_outputs: HashMap::new(),
            loading_bg_task_outputs: HashSet::new(),
            expanded_diff_footers: AnimatedDisclosureSet::new(),
            expanded_diff_file_lists: HashSet::new(),
            expanded_diff_files: AnimatedDisclosureSet::new(),
            expanded_diff_bodies: HashSet::new(),
            expanded_code_blocks: HashSet::new(),
            mermaid_code_blocks: HashSet::new(),
            stream_fade_items: HashMap::new(),
            hovered_message_row: None,
            cached_row_index_by_key: FxHashMap::default(),
            cached_turns_with_footer: FxHashSet::default(),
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
            minimap_turns: Arc::new(Vec::new()),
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
            cached_selection_snapshot: RefCell::new(None),
            dragging_selection: false,
            drag_origin: None,
            selection_menu_open: false,
            selection_context_menu: None,
            selection_context_menu_epoch: 0,
            link_menu: None,
            link_menu_epoch: 0,
            selection_registry: Rc::new(RefCell::new(SelectionRegistry::default())),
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
            last_stream_reconcile_at: None,
            deferred_flush_task: None,
            pending_vsync_flush: false,
            vsync_flush_generation: 0,
            reconcile_count: Cell::new(0),
            render_count: Cell::new(0),
            _subscriptions: vec![theme_sub, locale_sub],
        }
    }

    pub fn chat_id(&self) -> &ChatId {
        &self.chat_id
    }

    /// Configures compact embedded mode used inside `SubagentSheet` (hides turn fork/rewind
    /// actions and suppresses minimap notifications).
    pub fn set_compact_subagent_mode(&mut self, compact: bool, cx: &mut Context<Self>) {
        if self.compact_subagent_mode != compact {
            self.compact_subagent_mode = compact;

            cx.notify();
        }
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
        self.stream_fade_items.retain(|_, state| {
            !matches!(state, StreamFadeItemState::SettlingUntil(deadline) if now >= *deadline)
        });
    }

    fn mark_item_streaming(
        &mut self,
        item_id: &TranscriptItemId,
        duration_ms: u64,
        upgrade_animate_initial: bool,
    ) {
        if duration_ms == 0 {
            return;
        }

        match self.stream_fade_items.get_mut(item_id) {
            Some(StreamFadeItemState::Streaming { animate_initial }) => {
                if upgrade_animate_initial {
                    *animate_initial = true;
                }
            }
            Some(slot) => {
                *slot = StreamFadeItemState::Streaming {
                    animate_initial: true,
                };
            }
            None => {
                self.stream_fade_items.insert(
                    item_id.clone(),
                    StreamFadeItemState::Streaming {
                        animate_initial: true,
                    },
                );
            }
        }
    }

    fn mark_item_settling(&mut self, item_id: &TranscriptItemId, now: Instant, duration_ms: u64) {
        if duration_ms == 0 {
            self.stream_fade_items.remove(item_id);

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

    pub fn rows(&self) -> &[Arc<PreparedRow>] {
        self.grouper.rows()
    }

    /// Returns a compact plain-text preview of the latest assistant reply for Task Feed cards.
    pub fn latest_assistant_preview(&self) -> Option<String> {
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

        paths.len()
    }

    pub fn has_more_history(&self) -> bool {
        self.cursor.start_index > 0
    }

    pub fn latest_activity_at_ms(&self) -> Option<u64> {
        self.latest_activity_at_ms
    }

    pub fn is_loading_older_history(&self) -> bool {
        self.loading_older_history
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
            turns: Arc::clone(&self.minimap_turns),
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

        let update = self.reconcile_rows();

        self.apply_list_update(update, false);
        self.rebuild_minimap_turns(cx);

        cx.notify();
    }

    pub fn selection(&self) -> Option<&TranscriptSelection> {
        self.selection.as_ref()
    }

    pub fn selected_text(&self) -> String {
        let Some(selection) = &self.selection else {
            return String::new();
        };

        extract_selected_text(
            self.grouper.rows(),
            selection,
            &self.expanded_code_blocks,
            &self.expanded_work_groups,
            &self.semantic_groups,
            &self.expanded_tool_steps,
        )
    }

    pub fn is_selection_menu_open(&self) -> bool {
        self.selection_menu_open
    }

    pub fn is_selection_context_menu_open(&self) -> bool {
        self.selection_context_menu.is_some()
    }

    pub fn active_link_menu(&self) -> Option<&LinkMenuState> {
        self.link_menu.as_ref()
    }

    pub fn segment_bounds(&self, row_index: usize, segment_index: u32) -> Option<Bounds<Pixels>> {
        self.selection_registry
            .borrow()
            .segments()
            .iter()
            .find(|seg| seg.row_index == row_index && seg.id.segment_index == segment_index)
            .map(|seg| seg.bounds)
    }

    pub fn link_bounds(&self, href_substr: &str) -> Option<Bounds<Pixels>> {
        let registry = self.selection_registry.borrow();

        for seg in registry.segments() {
            for (range, href) in &seg.links {
                if href.contains(href_substr) {
                    let rects = compute_range_rects(&seg.layout, seg.text.as_ref(), range.clone());

                    if let Some(first) = rects.first().copied() {
                        return Some(first);
                    }
                }
            }
        }

        None
    }

    pub fn clear_selection(&mut self, cx: &mut Context<Self>) {
        let changed = self.selection.take().is_some()
            || self.selection_menu_open
            || self.selection_context_menu.take().is_some()
            || self.link_menu.take().is_some()
            || self.dragging_selection;

        self.dragging_selection = false;
        self.drag_origin = None;
        self.selection_menu_open = false;
        *self.cached_selection_snapshot.borrow_mut() = None;

        self.auto_scroll_pointer.set(None);

        self.auto_scroll_task = None;

        if changed {
            cx.notify();
        }
    }

    pub fn dismiss_floating_menus(&mut self, cx: &mut Context<Self>) {
        let changed = self.selection_menu_open
            || self.selection_context_menu.take().is_some()
            || self.link_menu.take().is_some();

        self.selection_menu_open = false;

        if changed {
            cx.notify();
        }
    }

    fn resolve_relative_path(&self, file_path: &str) -> Option<SharedString> {
        let root = self.workspace_root.as_deref()?;

        if let Some(rel) = relative_path_within_root(file_path, root) {
            return Some(SharedString::from(rel));
        }

        let normalized = normalize_local_path(file_path);

        if !normalized.is_empty() && !is_local_absolute_path(&normalized) {
            let clean = normalized.trim_start_matches("./");

            if !clean.is_empty() {
                return Some(SharedString::from(clean.to_string()));
            }
        }

        None
    }

    fn resolve_full_path(&self, file_path: &str) -> SharedString {
        let normalized = normalize_local_path(file_path);

        if is_local_absolute_path(&normalized) {
            return SharedString::from(normalized);
        }

        if let Some(root) = self.workspace_root.as_deref() {
            let norm_root = normalize_local_path(root);
            let root_trimmed = norm_root.trim_end_matches(['/', '\\']);
            let clean = normalized.trim_start_matches("./");

            if !root_trimmed.is_empty() && !clean.is_empty() {
                return SharedString::from(format!("{root_trimmed}/{clean}"));
            }
        }

        SharedString::from(normalized)
    }

    fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let had_overlay = self.link_menu.take().is_some()
            || self.selection_context_menu.take().is_some()
            || self.selection_menu_open;

        self.selection_menu_open = false;

        self.auto_scroll_pointer.set(None);

        self.auto_scroll_task = None;

        if event.click_count >= 2 {
            self.dragging_selection = false;
            self.drag_origin = None;

            let expanded = self
                .selection_registry
                .borrow()
                .expand_click_selection(event.position, event.click_count);

            if let Some(sel) = expanded {
                self.selection = Some(sel);
                self.selection_menu_open = !self.selected_text().trim().is_empty();

                window.focus(&self.focus_handle, cx);

                cx.notify();

                return;
            }
        }

        let hit = self
            .selection_registry
            .borrow()
            .hit_test_point(event.position);

        let had_selection = self.selection.take().is_some();

        self.drag_origin = Some(event.position);

        if let Some(pt) = hit {
            self.selection = Some(TranscriptSelection {
                anchor: pt.clone(),
                focus: pt,
            });

            self.dragging_selection = true;
        } else {
            self.dragging_selection = false;
        }

        if had_overlay || had_selection {
            cx.notify();
        }
    }

    fn handle_right_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dragging_selection = false;
        self.drag_origin = None;

        self.auto_scroll_pointer.set(None);

        self.auto_scroll_task = None;

        let link_hit = self
            .selection_registry
            .borrow()
            .hit_test_link(event.position);

        if let Some((href, anchor_bounds)) = link_hit
            && let Some(target) = classify_markdown_href(href.as_ref())
        {
            cx.stop_propagation();

            window.focus(&self.focus_handle, cx);

            self.selection_menu_open = false;
            self.selection_context_menu = None;

            self.open_link_menu(target, anchor_bounds);

            cx.notify();

            return;
        }

        let had_link_menu = self.link_menu.take().is_some();

        let in_active_selection = self.selection.as_ref().is_some_and(|sel| {
            !sel.is_collapsed()
                && self
                    .selection_registry
                    .borrow()
                    .selection_anchor_bounds(sel)
                    .is_some_and(|bounds| bounds.contains(&event.position))
        });

        if in_active_selection && !self.selected_text().trim().is_empty() {
            cx.stop_propagation();

            window.focus(&self.focus_handle, cx);

            self.selection_menu_open = false;
            self.selection_context_menu_epoch = self.selection_context_menu_epoch.wrapping_add(1);
            self.selection_context_menu = Some(event.position);

            cx.notify();

            return;
        }

        let had_context_menu = self.selection_context_menu.take().is_some();
        let had_selection_menu = self.selection_menu_open;

        self.selection_menu_open = false;

        if had_link_menu || had_context_menu || had_selection_menu {
            cx.notify();
        }
    }

    fn dismiss_selection_context_menu_if_epoch(&mut self, epoch: u64, cx: &mut Context<Self>) {
        if self.selection_context_menu_epoch == epoch
            && self.selection_context_menu.take().is_some()
        {
            cx.notify();
        }
    }

    fn open_link_menu(&mut self, target: DetectedTarget, anchor_bounds: Bounds<Pixels>) {
        let relative_path = match &target {
            DetectedTarget::LocalFile { file_path, .. } => {
                self.resolve_relative_path(file_path.as_ref())
            }
            DetectedTarget::ExternalUrl { .. } => None,
        };

        self.link_menu_epoch = self.link_menu_epoch.wrapping_add(1);

        self.link_menu = Some(LinkMenuState {
            target,
            relative_path,
            anchor_bounds,
        });
    }

    fn dismiss_link_menu_if_epoch(&mut self, epoch: u64, cx: &mut Context<Self>) {
        if self.link_menu_epoch == epoch && self.link_menu.take().is_some() {
            cx.notify();
        }
    }

    fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.dragging_selection {
            return;
        }

        if event.pressed_button != Some(MouseButton::Left) {
            self.finish_drag(event.position, event.modifiers.platform, window, cx);

            return;
        }

        let moved_enough = self.drag_origin.is_some_and(|origin| {
            let dx = f32::from(event.position.x - origin.x);
            let dy = f32::from(event.position.y - origin.y);

            dx.hypot(dy) > DRAG_SELECTION_THRESHOLD_PX
        });

        if !moved_enough {
            return;
        }

        self.update_drag_focus(event.position, cx);
        self.sync_drag_auto_scroll(event.position, cx);
    }

    fn handle_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.dragging_selection && self.drag_origin.is_none() {
            return;
        }

        self.finish_drag(event.position, event.modifiers.platform, window, cx);
    }

    fn update_drag_focus(&mut self, pos: Point<Pixels>, cx: &mut Context<Self>) -> bool {
        let Some(next_focus) = self.selection_registry.borrow().hit_test_point(pos) else {
            return false;
        };

        if let Some(selection) = self.selection.as_mut()
            && selection.focus != next_focus
        {
            selection.focus = next_focus;
            self.selection_menu_open = false;
            self.selection_context_menu = None;

            cx.notify();

            return true;
        }

        false
    }

    fn sync_drag_auto_scroll(&mut self, pos: Point<Pixels>, cx: &mut Context<Self>) {
        let bounds = self.frame_probe.borrow().viewport_bounds;

        if bounds.size.height <= px(0.0) {
            return;
        }

        let top_edge = bounds.top() + px(AUTO_SCROLL_EDGE_PX);
        let bottom_edge = bounds.bottom() - px(AUTO_SCROLL_EDGE_PX);
        let near_edge = pos.y < top_edge || pos.y > bottom_edge;

        if !near_edge {
            self.auto_scroll_pointer.set(None);

            self.auto_scroll_task = None;

            return;
        }

        self.auto_scroll_pointer.set(Some(pos));

        if self.auto_scroll_task.is_some() {
            return;
        }

        let pointer_cell = Rc::clone(&self.auto_scroll_pointer);
        let probe_cell = Rc::clone(&self.frame_probe);

        self.auto_scroll_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;

                let Some(pointer) = pointer_cell.get() else {
                    break;
                };

                let vp = probe_cell.borrow().viewport_bounds;

                let delta = if pointer.y < vp.top() + px(AUTO_SCROLL_EDGE_PX) {
                    -px(AUTO_SCROLL_STEP_PX)
                } else if pointer.y > vp.bottom() - px(AUTO_SCROLL_EDGE_PX) {
                    px(AUTO_SCROLL_STEP_PX)
                } else {
                    break;
                };

                let keep_going = this
                    .update(cx, |this, cx| {
                        if !this.dragging_selection {
                            this.auto_scroll_task = None;

                            return false;
                        }

                        this.list_state.scroll_by(delta);
                        let _ = this.update_drag_focus(pointer, cx);

                        true
                    })
                    .unwrap_or(false);

                if !keep_going {
                    break;
                }
            }
        }));
    }

    fn finish_drag(
        &mut self,
        pos: Point<Pixels>,
        platform_modifier: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let origin = self.drag_origin.take();

        self.dragging_selection = false;

        self.auto_scroll_pointer.set(None);

        self.auto_scroll_task = None;

        let drag_distance = origin.map_or(0.0, |start| {
            let dx = f32::from(pos.x - start.x);
            let dy = f32::from(pos.y - start.y);

            dx.hypot(dy)
        });

        if drag_distance <= DRAG_SELECTION_THRESHOLD_PX {
            let cleared_selection = self.selection.take().is_some()
                || self.selection_menu_open
                || self.selection_context_menu.take().is_some();

            self.selection_menu_open = false;

            let link_hit = self.selection_registry.borrow().hit_test_link(pos);

            let mut opened_link_menu = false;

            if let Some((href, anchor_bounds)) = link_hit
                && let Some(target) = classify_markdown_href(href.as_ref())
            {
                if platform_modifier {
                    self.open_detected_target(&target, cx);
                } else {
                    self.open_link_menu(target, anchor_bounds);

                    opened_link_menu = true;
                }
            }

            if opened_link_menu {
                window.focus(&self.focus_handle, cx);
            } else {
                cx.emit(ChatViewEvent::FocusComposer);
            }

            if cleared_selection || opened_link_menu {
                cx.notify();
            }

            return;
        }

        self.update_drag_focus(pos, cx);

        let text = self.selected_text();

        if self
            .selection
            .as_ref()
            .is_some_and(|sel| !sel.is_collapsed())
            && !text.trim().is_empty()
        {
            self.selection_menu_open = true;
            self.selection_context_menu = None;

            window.focus(&self.focus_handle, cx);
        } else {
            self.selection = None;
            self.selection_menu_open = false;
            self.selection_context_menu = None;

            cx.emit(ChatViewEvent::FocusComposer);
        }

        cx.notify();
    }

    fn resolve_selection_snapshot(
        &self,
        selection: &TranscriptSelection,
    ) -> (SharedString, Option<DetectedTarget>, bool) {
        if let Some(cached) = self.cached_selection_snapshot.borrow().as_ref()
            && cached.selection == *selection
            && cached.rows_generation == self.rows_generation
        {
            return (
                cached.selected_text.clone(),
                cached.detected.clone(),
                cached.in_shell_block,
            );
        }

        let raw_text = self.selected_text();
        let detected = detect_target_from_selection(&raw_text);
        let in_shell_block = self
            .selection_registry
            .borrow()
            .selection_in_shell_code_block(selection);
        let selected_text = SharedString::from(raw_text);

        *self.cached_selection_snapshot.borrow_mut() = Some(CachedSelectionSnapshot {
            selection: selection.clone(),
            rows_generation: self.rows_generation,
            selected_text: selected_text.clone(),
            detected: detected.clone(),
            in_shell_block,
        });

        (selected_text, detected, in_shell_block)
    }

    fn build_selection_menu_payload(
        &self,
        selected_text: SharedString,
        detected: Option<DetectedTarget>,
        in_shell_block: bool,
        cx: &Context<Self>,
    ) -> (Option<DetectedTarget>, SelectionMenuCallbacks) {
        let copy_text = selected_text.clone();
        let quote_text = selected_text.clone();
        let terminal_text = selected_text;

        let entity_copy = cx.entity().clone();
        let entity_quote = cx.entity().clone();

        let on_send_to_terminal = in_shell_block.then(|| {
            let entity_term = cx.entity().clone();
            let text = terminal_text;

            Rc::new(move |_window: &mut Window, cx: &mut App| {
                let text = text.clone();

                entity_term.update(cx, |this, cx| {
                    this.clear_selection(cx);

                    cx.emit(ChatViewEvent::SendToTerminal(text));
                });
            }) as Rc<dyn Fn(&mut Window, &mut App)>
        });

        let on_open_file = match &detected {
            Some(DetectedTarget::LocalFile { file_path, .. }) => {
                let entity_open = cx.entity().clone();
                let path = file_path.clone();

                Some(Rc::new(move |_window: &mut Window, cx: &mut App| {
                    let path = path.clone();

                    entity_open.update(cx, |this, cx| {
                        this.dismiss_floating_menus(cx);

                        cx.emit(ChatViewEvent::OpenFile(path));
                    });
                }) as Rc<dyn Fn(&mut Window, &mut App)>)
            }
            _ => None,
        };

        let on_add_reference = match &detected {
            Some(DetectedTarget::LocalFile { file_path, .. }) => {
                let entity_ref = cx.entity().clone();
                let path = file_path.clone();

                Some(Rc::new(move |_window: &mut Window, cx: &mut App| {
                    let path = path.clone();

                    entity_ref.update(cx, |this, cx| {
                        this.clear_selection(cx);

                        cx.emit(ChatViewEvent::AddFileReference(path));
                    });
                }) as Rc<dyn Fn(&mut Window, &mut App)>)
            }
            _ => None,
        };

        let on_open_url = match &detected {
            Some(DetectedTarget::ExternalUrl { url, .. }) => {
                let entity_url = cx.entity().clone();
                let url = url.clone();

                Some(Rc::new(move |_window: &mut Window, cx: &mut App| {
                    let url = url.clone();

                    entity_url.update(cx, |this, cx| {
                        this.dismiss_floating_menus(cx);

                        cx.emit(ChatViewEvent::OpenUrl(url));
                    });
                }) as Rc<dyn Fn(&mut Window, &mut App)>)
            }
            _ => None,
        };

        let callbacks = SelectionMenuCallbacks {
            on_copy: Rc::new(move |_window, cx| {
                let text = copy_text.clone();

                entity_copy.update(cx, |this, cx| {
                    this.dismiss_floating_menus(cx);

                    cx.emit(ChatViewEvent::CopyText(text));
                });
            }),
            on_quote: Rc::new(move |_window, cx| {
                let text = quote_text.clone();

                entity_quote.update(cx, |this, cx| {
                    this.clear_selection(cx);

                    cx.emit(ChatViewEvent::QuoteSelection(text));
                });
            }),
            on_send_to_terminal,
            on_open_file,
            on_add_reference,
            on_open_url,
        };

        (detected, callbacks)
    }

    fn open_detected_target(&self, target: &DetectedTarget, cx: &mut Context<Self>) {
        match target {
            DetectedTarget::LocalFile { file_path, .. } => {
                cx.emit(ChatViewEvent::OpenFile(file_path.clone()));
            }
            DetectedTarget::ExternalUrl { url, .. } => {
                cx.emit(ChatViewEvent::OpenUrl(url.clone()));
            }
        }
    }

    fn handle_key_down(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();

        if key == "escape" {
            if self.selection_context_menu.take().is_some() {
                cx.stop_propagation();

                cx.notify();

                return;
            }

            if self.link_menu.take().is_some() {
                cx.stop_propagation();

                cx.emit(ChatViewEvent::FocusComposer);
                cx.notify();

                return;
            }

            if self.selection.is_some() || self.selection_menu_open {
                cx.stop_propagation();
                self.clear_selection(cx);

                cx.emit(ChatViewEvent::FocusComposer);

                return;
            }
        }

        let copy_mod = if cfg!(target_os = "macos") {
            event.keystroke.modifiers.platform
        } else {
            event.keystroke.modifiers.control
        };

        if copy_mod
            && key.eq_ignore_ascii_case("c")
            && !event.keystroke.modifiers.alt
            && !event.keystroke.modifiers.shift
            && self
                .selection
                .as_ref()
                .is_some_and(|sel| !sel.is_collapsed())
        {
            let text = self.selected_text();

            if !text.is_empty() {
                cx.stop_propagation();

                self.selection_menu_open = false;
                self.selection_context_menu = None;

                cx.emit(ChatViewEvent::CopyText(SharedString::from(text)));
                cx.notify();
            }
        }
    }

    fn reconcile_selection_after_rows_changed(&mut self) {
        if let Some(selection) = self.selection.as_mut()
            && !selection.reconcile_row_indices_from_map(&self.cached_row_index_by_key)
        {
            self.selection = None;
            self.selection_menu_open = false;
            self.selection_context_menu = None;
            *self.cached_selection_snapshot.borrow_mut() = None;
        }
    }

    fn clear_pinned_jump(&mut self) {
        self.pinned_jump_turn = None;
    }

    fn emit_minimap_state(&self, cx: &mut Context<Self>) {
        if self.compact_subagent_mode {
            return;
        }

        cx.emit(ChatViewEvent::MinimapChanged {
            chat_id: self.chat_id.clone(),
            state: self.minimap_sync_state(),
        });
    }

    fn rebuild_minimap_turns(&mut self, cx: &mut Context<Self>) {
        if self.compact_subagent_mode {
            return;
        }

        let loaded =
            derive_loaded_minimap_turns(self.grouper.rows(), &self.items, self.cursor.start_index);

        let merged = merge_outline_with_loaded_turns(
            &self.outline_entries,
            &loaded,
            self.cursor.start_index,
        );

        let turns_changed = *self.minimap_turns != merged;
        let prev_len = self.minimap_turns.len();

        if turns_changed {
            self.minimap_turns = Arc::new(merged);

            if self.minimap_turns.len() > prev_len {
                self.pinned_jump_turn = None;
            }
        }

        let next_active = if self.minimap_turns.is_empty() {
            None
        } else if self.list_state.is_following_tail()
            || self.active_turn_index.is_none()
            || self.minimap_turns.len() > prev_len
        {
            Some(self.minimap_turns.len() - 1)
        } else {
            self.active_turn_index
                .map(|idx| idx.min(self.minimap_turns.len() - 1))
        };

        let active_changed = self.active_turn_index != next_active;

        self.active_turn_index = next_active;

        if turns_changed || active_changed {
            self.emit_minimap_state(cx);
        }
    }

    fn apply_minimap_probe(
        &mut self,
        next_active: Option<usize>,
        left_gutter_px: f32,
        viewport_height_px: f32,
        cx: &mut Context<Self>,
    ) {
        let active_changed = self.active_turn_index != next_active;
        let gutter_changed = (self.minimap_left_gutter_px - left_gutter_px).abs() >= 1.0;
        let height_changed = (self.minimap_viewport_height_px - viewport_height_px).abs() >= 1.0;

        if !active_changed && !gutter_changed && !height_changed {
            return;
        }

        self.active_turn_index = next_active;
        self.minimap_left_gutter_px = left_gutter_px;
        self.minimap_viewport_height_px = viewport_height_px;

        self.emit_minimap_state(cx);
    }

    fn set_plan_docked(&mut self, docked: bool, cx: &mut Context<Self>) {
        if self.plan_docked != docked {
            self.plan_docked = docked;

            cx.emit(ChatViewEvent::PlanDockedChanged {
                chat_id: self.chat_id.clone(),
                docked,
            });
        }
    }

    fn set_subagents_docked(&mut self, docked: bool, cx: &mut Context<Self>) {
        if self.compact_subagent_mode {
            return;
        }

        if self.subagents_docked != docked {
            self.subagents_docked = docked;

            cx.emit(ChatViewEvent::SubagentsDockedChanged {
                chat_id: self.chat_id.clone(),
                docked,
            });
        }
    }

    pub fn latest_metrics(&self) -> Option<&ChatTurnMetrics> {
        self.slots.turn_metrics.as_ref()
    }

    pub fn render_count(&self) -> usize {
        self.render_count.get()
    }

    pub fn latest_action_row_index(&self) -> Option<usize> {
        self.cached_latest_action_row_index
    }

    pub fn latest_action_target(&self) -> Option<MessageActionTarget> {
        let idx = self.cached_latest_action_row_index?;

        match self.grouper.get(idx)?.as_ref() {
            PreparedRow::TurnFooter(footer) => Some(MessageActionTarget::AgentTurn(footer.turn)),
            _ => None,
        }
    }

    fn compute_active_action_target(&self) -> Option<MessageActionTarget> {
        if let Some((_, target)) = &self.hovered_message_row
            && self.target_has_actions(target)
        {
            return Some(target.clone());
        }

        self.latest_action_target()
    }

    fn refresh_row_index_caches(&mut self) {
        let rows = self.grouper.rows();

        self.rows_generation = self.rows_generation.wrapping_add(1);
        self.cached_row_index_by_key.clear();
        self.cached_row_index_by_key.reserve(rows.len());
        self.cached_turns_with_footer.clear();
        self.cached_inline_plan_row_index = None;
        self.cached_active_subagent_row_indices.clear();

        for (idx, row) in rows.iter().enumerate() {
            self.cached_row_index_by_key.insert(row.key().clone(), idx);

            match row.as_ref() {
                PreparedRow::PlanCard(_) if self.cached_inline_plan_row_index.is_none() => {
                    self.cached_inline_plan_row_index = Some(idx);
                }
                PreparedRow::SubagentGroup(group)
                    if group
                        .entries
                        .iter()
                        .any(|entry| entry.summary.status.is_active()) =>
                {
                    self.cached_active_subagent_row_indices.push(idx);
                }
                PreparedRow::TurnFooter(footer) => {
                    self.cached_turns_with_footer.insert(footer.turn);
                }
                _ => {}
            }
        }

        self.cached_latest_action_row_index = latest_message_action_index(rows);
        self.cached_active_action_target = self.compute_active_action_target();
    }

    /// Returns the single message that should display its bottom quick-action bar.
    ///
    /// User bubbles only reveal their action bar while hovered. When idle after a completed
    /// assistant turn, that latest turn footer keeps its bar visible until another row is hovered.
    pub fn active_action_target(&self) -> Option<MessageActionTarget> {
        self.cached_active_action_target.clone()
    }

    pub fn set_message_row_hover(
        &mut self,
        row_key: SharedString,
        target: MessageActionTarget,
        hovered: bool,
        cx: &mut Context<Self>,
    ) {
        let prev_active = self.cached_active_action_target.clone();

        if hovered {
            self.hovered_message_row = Some((row_key, target));
        } else if self
            .hovered_message_row
            .as_ref()
            .is_some_and(|(active_key, _)| active_key == &row_key)
        {
            self.hovered_message_row = None;
        }

        let next_active = self.compute_active_action_target();

        if prev_active != next_active {
            self.cached_active_action_target = next_active;

            cx.notify();
        }
    }

    fn clear_hovered_message_row(&mut self, cx: &mut Context<Self>) {
        if self.hovered_message_row.take().is_none() {
            return;
        }

        let next_active = self.compute_active_action_target();

        if self.cached_active_action_target != next_active {
            self.cached_active_action_target = next_active;

            cx.notify();
        }
    }

    fn target_has_actions(&self, target: &MessageActionTarget) -> bool {
        match target {
            MessageActionTarget::User(key) => self
                .cached_row_index_by_key
                .get(key)
                .and_then(|&idx| self.grouper.get(idx))
                .is_some_and(|row| {
                    matches!(
                        row.as_ref(),
                        PreparedRow::UserMessage(user)
                            if !user.text.is_empty() || user.created_at_ms > 0
                    )
                }),
            MessageActionTarget::AgentTurn(turn) => self.cached_turns_with_footer.contains(turn),
        }
    }

    fn turn_reply_preview(&self, turn: u32) -> Option<SharedString> {
        let footer_text = self
            .grouper
            .rows()
            .iter()
            .rev()
            .find_map(|row| match row.as_ref() {
                PreparedRow::TurnFooter(footer)
                    if footer.turn == turn && !footer.copy_text.is_empty() =>
                {
                    Some(footer.copy_text.as_ref())
                }
                _ => None,
            })?;

        format_assistant_reply_preview(footer_text, 120).map(SharedString::from)
    }

    fn is_latest_turn(&self, turn: u32) -> bool {
        let max_item_turn = self
            .items
            .iter()
            .map(TranscriptItem::turn)
            .max()
            .unwrap_or(turn);

        let max_pending_turn = self
            .pending_user_messages
            .iter()
            .map(|msg| msg.turn)
            .max()
            .unwrap_or(0);

        let max_outline_turn = self
            .outline_entries
            .iter()
            .map(|entry| entry.turn)
            .max()
            .unwrap_or(0);

        let latest = max_item_turn.max(max_pending_turn).max(max_outline_turn);

        turn >= latest
    }

    pub fn set_chat_width(&mut self, width: ChatWidthPreference, cx: &mut Context<Self>) {
        if self.chat_width != width {
            self.chat_width = width;

            self.list_state.remeasure();

            cx.notify();
        }
    }

    pub fn is_turn_active(&self) -> bool {
        self.pending_status_label.is_some()
            || !self.pending_user_messages.is_empty()
            || matches!(
                self.slots.phase,
                ChatPhase::Prompting
                    | ChatPhase::AwaitingPermission
                    | ChatPhase::Cancelling
                    | ChatPhase::Starting
                    | ChatPhase::Replaying
            )
    }

    /// Immediately appends an optimistic user bubble and optional status shimmer so pressing Enter
    /// shows instant visual feedback while a cold provider CLI boots in the background.
    pub fn push_optimistic_user_message(
        &mut self,
        text: String,
        status_label: Option<SharedString>,
        cx: &mut Context<Self>,
    ) -> TranscriptItemId {
        self.push_optimistic_user_message_with_extras(
            text,
            Vec::new(),
            Vec::new(),
            status_label,
            cx,
        )
    }

    /// Appends an optimistic user bubble with optional image attachments and `@file` references.
    pub fn push_optimistic_user_message_with_extras(
        &mut self,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        status_label: Option<SharedString>,
        cx: &mut Context<Self>,
    ) -> TranscriptItemId {
        self.next_optimistic_seq = self.next_optimistic_seq.saturating_add(1);

        let id = TranscriptItemId::from(format!("optimistic-user-{}", self.next_optimistic_seq));
        let created_at = now_ms();

        let next_turn = self
            .items
            .last()
            .map_or(1, |item| item.turn().saturating_add(1));

        let references_opt = (!references.is_empty()).then_some(references);

        self.pending_user_messages.push(UserMessageItem {
            id: id.clone(),
            turn: next_turn,
            text,
            attachments,
            references: references_opt,
            created_at_ms: created_at,
        });

        self.pending_status_label = status_label;
        self.optimistic_turn_started_at_ms = Some(created_at);

        let next_optimistic_phase = match self.slots.phase {
            ChatPhase::Idle | ChatPhase::Error | ChatPhase::AuthRequired => {
                Some(ChatPhase::Starting)
            }
            ChatPhase::Ready => Some(ChatPhase::Prompting),
            _ => None,
        };

        if let Some(next_phase) = next_optimistic_phase {
            if self.optimistic_previous_phase.is_none() {
                self.optimistic_previous_phase = Some(self.slots.phase);
            }

            self.slots.phase = next_phase;
        }

        self.clear_deferred_stream_flush(true);

        let update = self.reconcile_rows();

        self.apply_list_update(update, false);
        self.list_state.set_follow_mode(FollowMode::Tail);

        self.show_scroll_to_bottom = false;
        self.scrolling_to_bottom = false;
        self.pinned_jump_turn = None;

        self.reconcile_docked_presence(cx);

        self.rebuild_minimap_turns(cx);
        self.sync_elapsed_ticker(cx);

        cx.notify();

        id
    }

    /// Removes a failed optimistic user bubble and clears the pending startup shimmer.
    pub fn rollback_optimistic_user_message(
        &mut self,
        item_id: &TranscriptItemId,
        cx: &mut Context<Self>,
    ) {
        let before = self.pending_user_messages.len();

        self.pending_user_messages
            .retain(|item| &item.id != item_id);

        let cleared_status = self.pending_status_label.take().is_some();

        if self.pending_user_messages.is_empty() {
            self.optimistic_turn_started_at_ms = None;

            if let Some(prev_phase) = self.optimistic_previous_phase.take()
                && matches!(self.slots.phase, ChatPhase::Starting | ChatPhase::Prompting)
            {
                self.slots.phase = prev_phase;
            } else if self.slots.phase == ChatPhase::Starting {
                self.slots.phase = ChatPhase::Idle;
            }
        }

        self.sync_elapsed_ticker(cx);

        if self.pending_user_messages.len() != before || cleared_status {
            let update = self.reconcile_rows();

            self.apply_list_update(update, false);
            self.rebuild_minimap_turns(cx);

            cx.notify();
        }
    }

    fn effective_turn_started_at_ms(&self) -> Option<u64> {
        self.slots
            .active_turn_started_at_ms
            .or(self.optimistic_turn_started_at_ms)
            .or_else(|| self.items.last().map(TranscriptItem::created_at_ms))
    }

    fn active_pending_status(&self) -> Option<PendingStatusInput> {
        if !self.is_turn_active() {
            return None;
        }

        let waiting_input = self
            .slots
            .pending_questions
            .as_ref()
            .is_some_and(|list| !list.is_empty())
            || self
                .slots
                .pending_url_elicitations
                .as_ref()
                .is_some_and(|list| !list.is_empty());

        let waiting_approval = self.slots.phase == ChatPhase::AwaitingPermission
            || !self.slots.pending_permissions.is_empty()
            || waiting_input;

        Some(PendingStatusInput {
            label: self.pending_status_label.clone(),
            started_at_ms: self.effective_turn_started_at_ms(),
            stopping: self.slots.phase == ChatPhase::Cancelling,
            waiting_approval,
            waiting_input,
        })
    }

    fn has_active_subagent_rows(&self) -> bool {
        !self.cached_active_subagent_row_indices.is_empty()
    }

    fn has_active_subagents(&self) -> bool {
        self.slots
            .subagents
            .as_deref()
            .is_some_and(|list| list.iter().any(|item| item.status.is_active()))
            || self.has_active_subagent_rows()
    }

    fn should_tick_elapsed(&self) -> bool {
        if !self.window_visible {
            return false;
        }

        let active_turn = self.is_turn_active()
            && self.slots.phase != ChatPhase::AwaitingPermission
            && self.slots.pending_permissions.is_empty();

        active_turn || self.has_active_subagent_rows()
    }

    fn sync_elapsed_ticker(&mut self, cx: &mut Context<Self>) {
        if !self.should_tick_elapsed() {
            self.elapsed_ticker = None;

            return;
        }

        if self.elapsed_ticker.is_some() {
            return;
        }

        self.elapsed_ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;

                let keep_running = this
                    .update(cx, |this, cx| {
                        if !this.should_tick_elapsed() {
                            this.elapsed_ticker = None;

                            return false;
                        }

                        cx.notify();

                        true
                    })
                    .unwrap_or(false);

                if !keep_running {
                    break;
                }
            }
        }));
    }

    fn reconcile_rows(&mut self) -> GrouperUpdate {
        self.reconcile_count.set(self.reconcile_count.get() + 1);

        let pending_status = self.active_pending_status();

        let update = self.grouper.reconcile_with_context(
            &self.items,
            &self.pending_user_messages,
            pending_status.as_ref(),
            &self.slots.plan,
            self.is_turn_active(),
            self.fork_info.as_ref(),
        );

        self.refresh_row_index_caches();

        update
    }

    fn clear_acknowledged_pending(&mut self, arrived_user_text: &str) {
        if let Some(pos) = self
            .pending_user_messages
            .iter()
            .position(|pending| pending.text.trim() == arrived_user_text.trim())
        {
            self.pending_user_messages.remove(pos);

            self.pending_status_label = None;
        }
    }

    /// Replaces the pane's transcript and slot state from a fresh `ChatSnapshot`.
    pub fn apply_snapshot(&mut self, snapshot: ChatSnapshot, cx: &mut Context<Self>) {
        let prev_phase = self.slots.phase;
        let prev_title = self.slots.title.clone();
        let prev_metrics = self.slots.turn_metrics.clone();

        self.cursor = snapshot.cursor;
        self.items = snapshot.items;
        self.slots = snapshot.slots;
        self.rebuild_attention_subagents();
        self.optimistic_previous_phase = None;
        self.hovered_message_row = None;
        self.loading_older_history = false;
        self.loading_bg_task_outputs.clear();

        if !self.bg_task_outputs.is_empty() {
            let live_bg_ids: FxHashSet<&BackgroundTaskId> = self
                .items
                .iter()
                .filter_map(|item| match item {
                    TranscriptItem::BackgroundTask(task) => Some(&task.task_id),
                    _ => None,
                })
                .collect();

            self.bg_task_outputs
                .retain(|id, _| live_bg_ids.contains(id));
        }

        self.clear_deferred_stream_flush(true);
        self.last_stream_reconcile_at = None;

        self.stream_fade_items.clear();

        for item in &self.items {
            match item {
                TranscriptItem::AssistantMessage(msg) if msg.streaming => {
                    self.stream_fade_items.insert(
                        msg.id.clone(),
                        StreamFadeItemState::Streaming {
                            animate_initial: false,
                        },
                    );
                }
                TranscriptItem::Thought(thought) if thought.streaming => {
                    self.stream_fade_items.insert(
                        thought.id.clone(),
                        StreamFadeItemState::Streaming {
                            animate_initial: false,
                        },
                    );
                }
                _ => {}
            }
        }

        if !self.pending_user_messages.is_empty() {
            let recent_texts: Vec<String> = self
                .items
                .iter()
                .rev()
                .take(4)
                .filter_map(|item| match item {
                    TranscriptItem::UserMessage(user) => Some(user.text.clone()),
                    _ => None,
                })
                .collect();

            for text in recent_texts {
                self.clear_acknowledged_pending(&text);
            }
        }

        if !matches!(
            self.slots.phase,
            ChatPhase::Idle | ChatPhase::Starting | ChatPhase::Prompting
        ) {
            self.pending_status_label = None;
            self.optimistic_turn_started_at_ms = None;
        }

        let update = self.reconcile_rows();

        self.apply_list_update(update, true);

        self.selection = None;
        self.selection_menu_open = false;
        self.selection_context_menu = None;
        self.link_menu = None;

        self.list_state.set_follow_mode(FollowMode::Tail);

        self.show_scroll_to_bottom = false;
        self.scrolling_to_bottom = false;
        self.pinned_jump_turn = None;

        self.reconcile_docked_presence(cx);

        self.rebuild_minimap_turns(cx);
        self.sync_elapsed_ticker(cx);

        self.latest_activity_at_ms = derive_last_chat_activity_at_ms(&self.items)
            .into_iter()
            .chain(self.slots.active_turn_started_at_ms)
            .chain(self.slots.last_model_activity_at_ms)
            .filter(|&ts| ts > 0)
            .max();

        cx.emit(ChatViewEvent::SlotsChanged {
            chat_id: self.chat_id.clone(),
            phase_changed: prev_phase != self.slots.phase,
            title_changed: prev_title != self.slots.title,
            composer_slots_changed: true,
        });

        if prev_metrics != self.slots.turn_metrics {
            cx.emit(ChatViewEvent::MetricsChanged {
                chat_id: self.chat_id.clone(),
                metrics: self.slots.turn_metrics.clone(),
            });
        }

        cx.notify();
    }

    /// Applies a coalesced batch of `ChatPatch` messages in a single frame with at most one `cx.notify()`.
    pub fn apply_patches_batch(
        &mut self,
        patches: &[ChatPatch],
        cx: &mut Context<Self>,
    ) -> PatchApplySummary {
        let mut summary = PatchApplySummary::default();
        let mut turn_settled = false;
        let mut user_message_arrived = false;
        let mut metrics_changed = false;
        let mut minimap_turns_dirty = false;
        let mut batch_activity_at_ms: Option<u64> = None;

        let fade_now = cx.background_executor().now();

        let fade_duration_ms = if !self.window_visible || cx.reduce_motion() {
            0
        } else {
            cx.theme().motion.stream_fade_ms
        };

        self.prune_expired_stream_fades(fade_now);

        for patch in patches {
            if patch.chat_id != self.chat_id {
                continue;
            }

            if patch.to_revision <= self.cursor.revision {
                continue;
            }

            if patch.from_revision > self.cursor.revision {
                summary.revision_gap = true;

                break;
            }

            for op in &patch.ops {
                match op {
                    ViewOp::AppendText { item_id, delta } => {
                        let mut appended_stream = false;

                        if let Some(item) = self
                            .items
                            .iter_mut()
                            .rev()
                            .find(|candidate| candidate.id() == item_id)
                        {
                            match item {
                                TranscriptItem::AssistantMessage(msg) => {
                                    msg.text.push_str(delta);

                                    summary.items_changed = true;
                                    appended_stream = true;

                                    if self
                                        .minimap_turns
                                        .last()
                                        .is_some_and(|turn| turn.assistant_preview.is_none())
                                        && !delta.trim().is_empty()
                                    {
                                        minimap_turns_dirty = true;
                                    }
                                }
                                TranscriptItem::Thought(thought) => {
                                    thought.text.push_str(delta);

                                    summary.items_changed = true;
                                    appended_stream = true;
                                }
                                _ => {}
                            }
                        }

                        if appended_stream {
                            self.mark_item_streaming(item_id, fade_duration_ms, true);
                        }
                    }
                    ViewOp::SetStreaming { item_id, streaming } => {
                        let mut changed_stream_state = false;

                        if let Some(item) = self
                            .items
                            .iter_mut()
                            .rev()
                            .find(|candidate| candidate.id() == item_id)
                        {
                            match item {
                                TranscriptItem::AssistantMessage(msg)
                                    if msg.streaming != *streaming =>
                                {
                                    msg.streaming = *streaming;
                                    summary.items_changed = true;
                                    changed_stream_state = true;

                                    if !*streaming {
                                        minimap_turns_dirty = true;
                                    }
                                }
                                TranscriptItem::Thought(thought)
                                    if thought.streaming != *streaming =>
                                {
                                    thought.streaming = *streaming;
                                    summary.items_changed = true;
                                    changed_stream_state = true;
                                }
                                _ => {}
                            }
                        }

                        if changed_stream_state {
                            if *streaming {
                                self.mark_item_streaming(item_id, fade_duration_ms, false);
                            } else {
                                self.mark_item_settling(item_id, fade_now, fade_duration_ms);
                            }
                        }
                    }
                    ViewOp::SpliceItems {
                        from_index,
                        delete_count,
                        items,
                    } => {
                        if *from_index >= self.cursor.start_index {
                            let local_start =
                                (*from_index - self.cursor.start_index).min(self.items.len());

                            let local_end = (local_start + *delete_count).min(self.items.len());

                            for incoming in items {
                                let item_ts = transcript_item_activity_at_ms(incoming);

                                if item_ts > 0 {
                                    batch_activity_at_ms = Some(
                                        batch_activity_at_ms
                                            .map_or(item_ts, |prev| prev.max(item_ts)),
                                    );
                                }

                                match incoming {
                                    TranscriptItem::TurnStatus(_) => {
                                        turn_settled = true;
                                        self.pending_status_label = None;
                                        self.optimistic_turn_started_at_ms = None;

                                        self.settle_all_streaming_fades(fade_now, fade_duration_ms);
                                    }
                                    TranscriptItem::UserMessage(user) => {
                                        user_message_arrived = true;

                                        self.clear_acknowledged_pending(&user.text);
                                    }
                                    TranscriptItem::AssistantMessage(msg) => {
                                        self.pending_status_label = None;

                                        if msg.streaming {
                                            self.mark_item_streaming(
                                                &msg.id,
                                                fade_duration_ms,
                                                false,
                                            );
                                        } else {
                                            self.mark_item_settling(
                                                &msg.id,
                                                fade_now,
                                                fade_duration_ms,
                                            );
                                        }
                                    }
                                    TranscriptItem::Thought(thought) => {
                                        self.pending_status_label = None;

                                        if thought.streaming {
                                            self.mark_item_streaming(
                                                &thought.id,
                                                fade_duration_ms,
                                                false,
                                            );
                                        } else {
                                            self.mark_item_settling(
                                                &thought.id,
                                                fade_now,
                                                fade_duration_ms,
                                            );
                                        }
                                    }
                                    TranscriptItem::ToolCall(_) => {
                                        self.pending_status_label = None;
                                    }
                                    _ => {}
                                }
                            }

                            self.items
                                .splice(local_start..local_end, items.iter().cloned());

                            self.cursor.end_index = self.cursor.start_index + self.items.len();
                            self.cursor.total_items = self.cursor.end_index;
                            summary.items_changed = true;
                            minimap_turns_dirty = true;
                        } else if items.is_empty()
                            && from_index.saturating_add(*delete_count) >= self.cursor.start_index
                        {
                            let overlap = from_index
                                .saturating_add(*delete_count)
                                .saturating_sub(self.cursor.start_index)
                                .min(self.items.len());

                            self.items.drain(0..overlap);

                            self.cursor.start_index = *from_index;
                            self.cursor.end_index = self.cursor.start_index + self.items.len();
                            self.cursor.total_items = self.cursor.end_index;
                            summary.items_changed = true;
                            minimap_turns_dirty = true;
                        }
                    }
                    ViewOp::ReplaceSlot { slot } => {
                        match slot {
                            ViewSlotPatch::ActiveTurnStartedAtMs(Some(ts))
                            | ViewSlotPatch::LastModelActivityAtMs(Some(ts))
                                if *ts > 0 =>
                            {
                                batch_activity_at_ms =
                                    Some(batch_activity_at_ms.map_or(*ts, |prev| prev.max(*ts)));
                            }
                            _ => {}
                        }

                        self.apply_slot_patch(slot, &mut summary, &mut metrics_changed);
                    }
                }
            }

            self.cursor.revision = patch.to_revision;
        }

        let mut activity_at_changed = false;

        if let Some(ts) = batch_activity_at_ms
            && self.latest_activity_at_ms.is_none_or(|prev| ts > prev)
        {
            self.latest_activity_at_ms = Some(ts);
            activity_at_changed = true;
        }

        if summary.phase_changed
            || summary.title_changed
            || summary.composer_slots_changed
            || activity_at_changed
        {
            cx.emit(ChatViewEvent::SlotsChanged {
                chat_id: self.chat_id.clone(),
                phase_changed: summary.phase_changed,
                title_changed: summary.title_changed,
                composer_slots_changed: summary.composer_slots_changed,
            });
        }

        if metrics_changed {
            cx.emit(ChatViewEvent::MetricsChanged {
                chat_id: self.chat_id.clone(),
                metrics: self.slots.turn_metrics.clone(),
            });
        }

        if !self.window_visible {
            if summary.items_changed || summary.phase_changed {
                self.deferred_rows_dirty = true;
            }

            if minimap_turns_dirty {
                self.deferred_minimap_dirty = true;
            }

            if self.slots.plan.is_empty() || !self.is_turn_active() {
                self.set_plan_docked(false, cx);
            }

            if !self.has_active_subagents() {
                self.set_subagents_docked(false, cx);
            }

            self.sync_elapsed_ticker(cx);

            return summary;
        }

        let needs_row_reconcile = summary.items_changed || summary.phase_changed;

        let is_urgent = summary.phase_changed
            || summary.title_changed
            || summary.composer_slots_changed
            || turn_settled
            || user_message_arrived;

        if needs_row_reconcile {
            self.deferred_rows_dirty = true;
        }

        if minimap_turns_dirty {
            self.deferred_minimap_dirty = true;
        }

        if is_urgent {
            self.deferred_flush_task = None;

            if self.deferred_rows_dirty || self.deferred_minimap_dirty {
                self.flush_deferred_stream_updates(cx);
            } else if summary.title_changed {
                cx.notify();
            }
        } else if needs_row_reconcile {
            self.schedule_paced_stream_flush(cx);
        }

        summary
    }

    fn clear_deferred_stream_flush(&mut self, clear_dirty: bool) {
        if clear_dirty {
            self.deferred_rows_dirty = false;
            self.deferred_minimap_dirty = false;
        }

        self.deferred_flush_task = None;
        self.pending_vsync_flush = false;
        self.vsync_flush_generation = self.vsync_flush_generation.wrapping_add(1);
    }

    fn reconcile_docked_presence(&mut self, cx: &mut Context<Self>) {
        if self.inline_plan_row_index().is_none() {
            self.set_plan_docked(false, cx);
        }

        if !self.has_active_subagents() {
            self.set_subagents_docked(false, cx);
        }
    }

    fn flush_deferred_stream_updates(&mut self, cx: &mut Context<Self>) {
        self.flush_deferred_stream_updates_impl(false, cx);
    }

    fn flush_deferred_stream_updates_impl(&mut self, in_render: bool, cx: &mut Context<Self>) {
        if !self.window_visible {
            return;
        }

        let rows_dirty = self.deferred_rows_dirty;
        let minimap_dirty = self.deferred_minimap_dirty;

        self.clear_deferred_stream_flush(true);

        if !rows_dirty && !minimap_dirty {
            return;
        }

        self.last_stream_reconcile_at = Some(cx.background_executor().now());

        if rows_dirty {
            let update = self.reconcile_rows();

            self.apply_list_update(update, false);
            self.reconcile_selection_after_rows_changed();
            self.sync_elapsed_ticker(cx);

            if !in_render {
                self.reconcile_docked_presence(cx);
            }
        }

        if minimap_dirty {
            if in_render {
                let weak_self = cx.weak_entity();

                cx.defer(move |cx| {
                    let _ = weak_self.update(cx, |this, cx| {
                        this.rebuild_minimap_turns(cx);
                    });
                });
            } else {
                self.rebuild_minimap_turns(cx);
            }
        }

        if !in_render {
            cx.notify();
        }
    }

    fn schedule_paced_stream_flush(&mut self, cx: &mut Context<Self>) {
        let target_interval = self
            .frame_rate_limit
            .frame_interval(self.display_refresh_interval);

        let now = cx.background_executor().now();

        let elapsed = self
            .last_stream_reconcile_at
            .map(|last| now.saturating_duration_since(last));

        if elapsed.is_none_or(|delta| delta >= target_interval) {
            self.deferred_flush_task = None;

            self.flush_deferred_stream_updates(cx);

            return;
        }

        let remaining = target_interval.saturating_sub(elapsed.unwrap_or(Duration::ZERO));

        match self.frame_rate_limit {
            FrameRateLimit::Vsync => {
                if let Some(window_handle) = self.render_window {
                    self.schedule_vsync_flush(window_handle, cx);
                } else {
                    self.schedule_interval_flush(remaining, cx);
                }
            }
            _ => {
                self.schedule_interval_flush(remaining, cx);
            }
        }
    }

    fn schedule_interval_flush(&mut self, remaining: Duration, cx: &mut Context<Self>) {
        if self.deferred_flush_task.is_some() {
            return;
        }

        self.deferred_flush_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(remaining).await;

            let _ = this.update(cx, |this, cx| {
                this.deferred_flush_task = None;

                this.flush_deferred_stream_updates(cx);
            });
        }));
    }

    fn schedule_vsync_flush(&mut self, window_handle: AnyWindowHandle, cx: &mut Context<Self>) {
        if self.pending_vsync_flush {
            return;
        }

        self.pending_vsync_flush = true;
        self.vsync_flush_generation = self.vsync_flush_generation.wrapping_add(1);

        let generation = self.vsync_flush_generation;
        let weak_self = cx.weak_entity();

        let scheduled = window_handle
            .update(cx, |_root, window, _cx| {
                window.on_next_frame(move |_window, cx| {
                    let _ = weak_self.update(cx, |this, cx| {
                        if this.vsync_flush_generation != generation {
                            return;
                        }

                        this.pending_vsync_flush = false;

                        this.flush_deferred_stream_updates(cx);
                    });
                });
            })
            .is_ok();

        if !scheduled {
            self.pending_vsync_flush = false;

            self.flush_deferred_stream_updates(cx);
        }
    }

    fn apply_slot_patch(
        &mut self,
        slot: &ViewSlotPatch,
        summary: &mut PatchApplySummary,
        metrics_changed: &mut bool,
    ) {
        match slot {
            ViewSlotPatch::Phase(next_phase) => {
                self.optimistic_previous_phase = None;

                if self.slots.phase != *next_phase {
                    self.slots.phase = *next_phase;
                    summary.phase_changed = true;
                    summary.composer_slots_changed = true;

                    let is_terminal_phase = matches!(
                        *next_phase,
                        ChatPhase::Error | ChatPhase::AuthRequired | ChatPhase::Closed
                    );

                    let is_idle_after_ack =
                        matches!(*next_phase, ChatPhase::Idle | ChatPhase::Ready)
                            && self.pending_user_messages.is_empty();

                    if is_terminal_phase || is_idle_after_ack {
                        self.pending_status_label = None;
                        self.optimistic_turn_started_at_ms = None;
                    }
                }
            }
            ViewSlotPatch::Title(next_title) => {
                if self.slots.title != *next_title {
                    self.slots.title = next_title.clone();
                    summary.title_changed = true;
                }
            }
            ViewSlotPatch::ConfigOptions(options) => {
                if self.slots.config_options != *options {
                    self.slots.config_options = options.clone();
                    summary.composer_slots_changed = true;
                }
            }
            ViewSlotPatch::Commands(commands) => {
                if self.slots.commands != *commands {
                    self.slots.commands = commands.clone();
                    summary.composer_slots_changed = true;
                }
            }
            ViewSlotPatch::Plan(plan) => {
                if self.slots.plan != *plan {
                    self.slots.plan = plan.clone();
                    summary.items_changed = true;
                    summary.composer_slots_changed = true;
                }
            }
            ViewSlotPatch::PendingPermissions(perms) => {
                if self.slots.pending_permissions != *perms {
                    self.slots.pending_permissions = perms.clone();
                    self.rebuild_attention_subagents();
                    summary.items_changed = true;
                    summary.composer_slots_changed = true;
                }
            }
            ViewSlotPatch::PendingQuestions(questions) => {
                let next = Some(questions.clone());

                if self.slots.pending_questions != next {
                    self.slots.pending_questions = next;
                    self.rebuild_attention_subagents();
                    summary.items_changed = true;
                    summary.composer_slots_changed = true;
                }
            }
            ViewSlotPatch::PendingUrlElicitations(urls) => {
                let next = Some(urls.clone());

                if self.slots.pending_url_elicitations != next {
                    self.slots.pending_url_elicitations = next;
                    self.rebuild_attention_subagents();
                    summary.items_changed = true;
                    summary.composer_slots_changed = true;
                }
            }
            ViewSlotPatch::Usage(usage) => {
                if self.slots.usage != *usage {
                    self.slots.usage = *usage;
                    summary.composer_slots_changed = true;
                }
            }
            ViewSlotPatch::TurnMetrics(metrics) => {
                if self.slots.turn_metrics != *metrics {
                    self.slots.turn_metrics = metrics.clone();
                    *metrics_changed = true;
                }
            }
            ViewSlotPatch::LastError(err) => {
                if self.slots.last_error != *err {
                    self.slots.last_error = err.clone();
                    summary.composer_slots_changed = true;
                }
            }
            ViewSlotPatch::SupportsImages(supported) => {
                self.slots.supports_images = Some(*supported);
                summary.composer_slots_changed = true;
            }
            ViewSlotPatch::QueuedPrompts(queued) => {
                let next = Some(queued.clone());

                if self.slots.queued_prompts != next {
                    self.slots.queued_prompts = next;
                    summary.composer_slots_changed = true;
                }
            }
            ViewSlotPatch::QueuePausedReason(reason) => {
                if self.slots.queue_paused_reason != *reason {
                    self.slots.queue_paused_reason = *reason;
                    summary.composer_slots_changed = true;
                }
            }
            ViewSlotPatch::SteeringMode(mode) => {
                self.slots.steering_mode = Some(*mode);
                summary.composer_slots_changed = true;
            }
            ViewSlotPatch::ActiveTurnStartedAtMs(started_at) => {
                self.slots.active_turn_started_at_ms = *started_at;
            }
            ViewSlotPatch::LastModelActivityAtMs(ts) => {
                if self.slots.last_model_activity_at_ms != *ts {
                    self.slots.last_model_activity_at_ms = *ts;
                    summary.composer_slots_changed = true;
                }
            }
            ViewSlotPatch::Subagents(subagents) => {
                self.slots.subagents = Some(subagents.clone());
                summary.composer_slots_changed = true;
            }
            ViewSlotPatch::BackgroundTasks(tasks) => {
                self.slots.background_tasks = Some(tasks.clone());
                summary.composer_slots_changed = true;
            }
            ViewSlotPatch::LatestPlanArtifact(artifact) => {
                self.slots.latest_plan_artifact = artifact.clone();
                summary.composer_slots_changed = true;
            }
            ViewSlotPatch::CanBackgroundTools(can_bg) => {
                self.slots.can_background_tools = Some(*can_bg);
            }
            ViewSlotPatch::RewindCapabilities(caps) => {
                let next = Some(*caps);

                if self.slots.rewind_capabilities != next {
                    self.slots.rewind_capabilities = next;
                    summary.items_changed = true;
                }
            }
        }
    }

    /// Prepends an older SQLite transcript page while preserving the reader's visual position.
    pub fn prepend_history_page(
        &mut self,
        older_items: Vec<TranscriptItem>,
        new_start_index: usize,
        total_items: usize,
        cx: &mut Context<Self>,
    ) {
        self.loading_older_history = false;

        if older_items.is_empty() || new_start_index >= self.cursor.start_index {
            self.cursor.start_index = self.cursor.start_index.min(new_start_index);

            cx.notify();

            return;
        }

        // Freeze scroll anchor before prepending rows so the viewport never jumps upward.
        self.list_state.freeze_scroll_position();

        let mut merged = Vec::with_capacity(older_items.len() + self.items.len());

        merged.extend(older_items);
        merged.append(&mut self.items);

        self.items = merged;
        self.cursor.start_index = new_start_index;
        self.cursor.total_items = total_items.max(self.cursor.start_index + self.items.len());

        let update = self.reconcile_rows();

        self.apply_list_update(update, false);
        self.reconcile_selection_after_rows_changed();
        self.rebuild_minimap_turns(cx);

        cx.notify();
    }

    pub fn mark_history_load_failed(&mut self, cx: &mut Context<Self>) {
        if self.loading_older_history {
            self.loading_older_history = false;

            cx.notify();
        }
    }

    pub fn scroll_to_bottom(&mut self, cx: &mut Context<Self>) {
        self.pinned_jump_turn = None;
        self.scrolling_to_bottom = true;

        self.list_state.scroll_to_end_smooth();

        self.show_scroll_to_bottom = false;

        cx.notify();
    }

    fn reconcile_scroll_chrome(
        &mut self,
        raw_show_button: bool,
        scrollbar_dragging: bool,
        scroll_top_px: f32,
    ) -> bool {
        let mut changed = false;

        if !raw_show_button || scrollbar_dragging {
            self.scrolling_to_bottom = false;
        }

        let next_top_fade = scroll_top_px > 2.0;

        if self.show_top_fade != next_top_fade {
            self.show_top_fade = next_top_fade;
            changed = true;
        }

        let next_show_button = raw_show_button && !self.scrolling_to_bottom;

        if self.show_scroll_to_bottom != next_show_button {
            self.show_scroll_to_bottom = next_show_button;
            changed = true;
        }

        changed
    }

    fn toggle_disclosure_entry(
        &mut self,
        key: SharedString,
        accessor: fn(&mut Self) -> &mut AnimatedDisclosureSet,
        by_prefix: bool,
        focus_composer: bool,
        cx: &mut Context<Self>,
    ) {
        if self.is_turn_active() {
            self.list_state.pause_following_tail();
        }

        let on_unmount: fn(&mut Self, &SharedString, &mut Context<Self>) = if by_prefix {
            |this, id, _cx| {
                this.rows_generation = this.rows_generation.wrapping_add(1);
                this.remeasure_row_by_prefix(id);
            }
        } else {
            |this, id, _cx| {
                this.rows_generation = this.rows_generation.wrapping_add(1);
                this.remeasure_row_by_key(id);
            }
        };

        self.rows_generation = self.rows_generation.wrapping_add(1);
        accessor(self).toggle(key.clone(), accessor, on_unmount, cx);

        if by_prefix {
            self.remeasure_row_by_prefix(&key);
        } else {
            self.remeasure_row_by_key(&key);
        }

        if focus_composer {
            cx.emit(ChatViewEvent::FocusComposer);
        }

        cx.notify();
    }

    fn toggle_key_set(
        &mut self,
        key: SharedString,
        accessor: fn(&mut Self) -> &mut HashSet<SharedString>,
        cx: &mut Context<Self>,
    ) {
        if self.is_turn_active() {
            self.list_state.pause_following_tail();
        }

        let set = accessor(self);

        if !set.remove(&key) {
            set.insert(key.clone());
        }

        self.rows_generation = self.rows_generation.wrapping_add(1);
        self.remeasure_row_by_prefix(&key);

        cx.emit(ChatViewEvent::FocusComposer);
        cx.notify();
    }

    pub fn toggle_work_group(&mut self, key: SharedString, cx: &mut Context<Self>) {
        self.toggle_disclosure_entry(key, |this| &mut this.expanded_work_groups, false, true, cx);
    }

    pub fn toggle_plan_chip(&mut self, key: SharedString, cx: &mut Context<Self>) {
        self.toggle_disclosure_entry(key, |this| &mut this.expanded_plan_chips, false, true, cx);
    }

    pub fn toggle_semantic_group(&mut self, group_id: SharedString, cx: &mut Context<Self>) {
        self.toggle_disclosure_entry(group_id, |this| &mut this.semantic_groups, true, true, cx);
    }

    pub fn toggle_tool_step(&mut self, step_id: SharedString, cx: &mut Context<Self>) {
        self.toggle_disclosure_entry(
            step_id,
            |this| &mut this.expanded_tool_steps,
            true,
            true,
            cx,
        );
    }

    pub fn toggle_subagent_group(&mut self, key: SharedString, cx: &mut Context<Self>) {
        let focus = !self.compact_subagent_mode;

        self.toggle_disclosure_entry(
            key,
            |this| &mut this.expanded_subagent_groups,
            false,
            focus,
            cx,
        );
    }

    pub fn toggle_subagent_card(&mut self, card_key: SharedString, cx: &mut Context<Self>) {
        let focus = !self.compact_subagent_mode;

        self.toggle_disclosure_entry(
            card_key,
            |this| &mut this.expanded_subagent_cards,
            true,
            focus,
            cx,
        );
    }

    pub fn toggle_background_task_entry(
        &mut self,
        entry_key: SharedString,
        row_key: SharedString,
        task_id: BackgroundTaskId,
        needs_lazy_load: bool,
        cx: &mut Context<Self>,
    ) {
        if self.is_turn_active() {
            self.list_state.pause_following_tail();
        }

        let opening = !self.expanded_background_tasks.is_open(&entry_key);

        self.expanded_background_tasks.toggle(
            entry_key,
            |this| &mut this.expanded_background_tasks,
            |this, id, _cx| this.remeasure_row_by_prefix(id),
            cx,
        );

        self.remeasure_row_by_key(&row_key);

        if opening
            && needs_lazy_load
            && !self.bg_task_outputs.contains_key(&task_id)
            && self.loading_bg_task_outputs.insert(task_id.clone())
        {
            cx.emit(ChatViewEvent::LoadBackgroundTaskOutput {
                chat_id: self.chat_id.clone(),
                task_id,
            });
        }

        cx.notify();
    }

    /// Stores asynchronously loaded background task output for inline expanded transcript rows.
    pub fn set_background_task_output(
        &mut self,
        task_id: BackgroundTaskId,
        output: Option<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.loading_bg_task_outputs.remove(&task_id);

        if let Some(text) = output
            && !text.trim().is_empty()
        {
            const MAX_BG_TASK_OUTPUT_CACHE: usize = 64;

            if !self.bg_task_outputs.contains_key(&task_id)
                && self.bg_task_outputs.len() >= MAX_BG_TASK_OUTPUT_CACHE
                && let Some(evict_id) = self.bg_task_outputs.keys().next().cloned()
            {
                self.bg_task_outputs.remove(&evict_id);
            }

            self.bg_task_outputs.insert(task_id.clone(), text);
        }

        let affected_keys: Vec<SharedString> = self
            .grouper
            .rows()
            .iter()
            .filter_map(|row| match row.as_ref() {
                PreparedRow::BackgroundTaskGroup(group)
                    if group.entries.iter().any(|e| e.task_id == task_id) =>
                {
                    Some(group.key.clone())
                }
                _ => None,
            })
            .collect();

        for key in affected_keys {
            self.remeasure_row_by_key(&key);
        }

        cx.notify();
    }

    pub fn toggle_diff_footer(&mut self, key: SharedString, cx: &mut Context<Self>) {
        self.toggle_disclosure_entry(key, |this| &mut this.expanded_diff_footers, false, true, cx);
    }

    pub fn review_diff_footer(&mut self, key: SharedString, cx: &mut Context<Self>) {
        if self.is_turn_active() {
            self.list_state.pause_following_tail();
        }

        let footer_was_open = self.expanded_diff_footers.is_open(&key);

        self.expanded_diff_footers.open(
            key.clone(),
            |this| &mut this.expanded_diff_footers,
            |this, key, _cx| this.remeasure_row_by_key(key),
            cx,
        );

        let file_count = self
            .cached_row_index_by_key
            .get(&key)
            .and_then(|&idx| self.grouper.get(idx))
            .and_then(|row| match row.as_ref() {
                PreparedRow::TurnFooter(footer) => Some(footer.diff_files.len()),
                _ => None,
            })
            .unwrap_or(0);

        let visible_limit = if self.expanded_diff_file_lists.contains(&key) {
            file_count
        } else {
            file_count.min(INITIAL_VISIBLE_DIFF_FILES)
        };

        for file_idx in 0..visible_limit {
            let file_key = SharedString::from(format!("{key}-file-{file_idx}"));

            if footer_was_open {
                self.expanded_diff_files.open(
                    file_key,
                    |this| &mut this.expanded_diff_files,
                    |this, id, _cx| this.remeasure_row_by_prefix(id),
                    cx,
                );
            } else {
                self.expanded_diff_files.open_immediately(file_key);
            }
        }

        self.remeasure_row_by_key(&key);

        cx.emit(ChatViewEvent::FocusComposer);
        cx.notify();
    }

    pub fn show_all_diff_files(&mut self, key: SharedString, cx: &mut Context<Self>) {
        if self.is_turn_active() {
            self.list_state.pause_following_tail();
        }

        if self.expanded_diff_file_lists.insert(key.clone()) {
            self.remeasure_row_by_key(&key);

            cx.notify();
        }

        cx.emit(ChatViewEvent::FocusComposer);
    }

    pub fn toggle_diff_file(&mut self, file_key: SharedString, cx: &mut Context<Self>) {
        self.toggle_disclosure_entry(
            file_key,
            |this| &mut this.expanded_diff_files,
            true,
            true,
            cx,
        );
    }

    pub fn toggle_diff_body(&mut self, card_key: SharedString, cx: &mut Context<Self>) {
        self.toggle_key_set(card_key, |this| &mut this.expanded_diff_bodies, cx);
    }

    pub fn toggle_code_block(&mut self, block_key: SharedString, cx: &mut Context<Self>) {
        self.toggle_key_set(block_key, |this| &mut this.expanded_code_blocks, cx);
    }

    pub fn toggle_mermaid_code(&mut self, block_key: SharedString, cx: &mut Context<Self>) {
        self.toggle_key_set(block_key, |this| &mut this.mermaid_code_blocks, cx);
    }

    fn apply_list_update(&self, update: GrouperUpdate, force_reset: bool) {
        if force_reset {
            self.list_state.reset(self.grouper.len());

            return;
        }

        match update {
            GrouperUpdate::NoChange => {}
            GrouperUpdate::Remeasure(range) => {
                if !range.is_empty() {
                    self.list_state.remeasure_items(range);
                }
            }
            GrouperUpdate::Splice {
                old_range,
                new_count,
            } => {
                self.list_state.splice(old_range, new_count);
            }
        }
    }

    fn remeasure_row_by_key(&self, key: &SharedString) {
        if let Some(&pos) = self.cached_row_index_by_key.get(key) {
            self.list_state.remeasure_items(Range {
                start: pos,
                end: pos + 1,
            });
        }
    }

    fn remeasure_row_by_prefix(&self, derived_key: &str) {
        if let Some(pos) = self.grouper.rows().iter().position(|row| {
            let row_key = row.key().as_ref();

            derived_key == row_key
                || derived_key
                    .strip_prefix(row_key)
                    .is_some_and(|rest| rest.starts_with('-'))
        }) {
            self.list_state.remeasure_items(Range {
                start: pos,
                end: pos + 1,
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_row(
        &self,
        index: usize,
        frame_now_ms: u64,
        entity: Entity<Self>,
        pending_highlights: &mut Vec<HighlightRequest>,
        pending_images: &mut Vec<ImageDecodeRequest>,
        pending_mermaid: &mut Vec<MermaidRenderRequest>,
        cx: &App,
    ) -> AnyElement {
        let Some(row) = self.grouper.get(index).cloned() else {
            return div().into_any_element();
        };

        let active_target = self.active_action_target();
        let selection_bg = cx.theme().accent.opacity(0.24);
        let cbs = &self.row_callbacks;

        let fade_duration_ms = if !self.window_visible || cx.reduce_motion() {
            0
        } else {
            cx.theme().motion.stream_fade_ms
        };

        let fade_lookup = (!self.stream_fade_items.is_empty() && fade_duration_ms > 0).then(|| {
            StreamFadeLookup {
                items: &self.stream_fade_items,
                now: cx.background_executor().now(),
                duration_ms: fade_duration_ms,
            }
        });

        let sel_ctx = SelectionRenderContext::new(
            row.key().clone(),
            index,
            self.selection.as_ref(),
            selection_bg,
            Rc::clone(&self.selection_registry),
        );

        let agent_hover_target = match row.as_ref() {
            PreparedRow::AssistantMarkdown(assistant) => {
                Some((assistant.key.clone(), assistant.turn))
            }
            PreparedRow::WorkGroup(work) => Some((work.key.clone(), work.turn)),
            PreparedRow::TurnFooter(footer) => Some((footer.key.clone(), footer.turn)),
            _ => None,
        };

        let content = match row.as_ref() {
            PreparedRow::ForkBanner(banner) => render_fork_banner(&banner.info, entity.clone(), cx),
            PreparedRow::ForkBoundary(_) => render_fork_boundary(cx),
            PreparedRow::UserMessage(user) => {
                let entity_hover = entity.clone();
                let hover_key = user.key.clone();

                let show_actions =
                    active_target.as_ref() == Some(&MessageActionTarget::User(user.key.clone()));

                let has_actions = !user.text.is_empty() || user.created_at_ms > 0;

                let on_hover = has_actions.then(|| {
                    Rc::new(move |hovered: bool, _window: &mut Window, cx: &mut App| {
                        let key = hover_key.clone();

                        entity_hover.update(cx, |this, cx| {
                            this.set_message_row_hover(
                                key.clone(),
                                MessageActionTarget::User(key),
                                hovered,
                                cx,
                            );
                        });
                    }) as Rc<dyn Fn(bool, &mut Window, &mut App)>
                });

                let rewind_caps = self.slots.rewind_capabilities.unwrap_or_default();

                let on_rewind =
                    (!self.compact_subagent_mode && !self.is_turn_active() && rewind_caps.any())
                        .then(|| {
                            let entity_rewind = entity.clone();
                            let chat_id = self.chat_id.clone();

                            let preview = format_assistant_reply_preview(user.text.as_ref(), 160)
                                .map(SharedString::from);

                            Rc::new(move |turn, _window: &mut Window, cx: &mut App| {
                                let chat_id = chat_id.clone();
                                let preview = preview.clone();

                                entity_rewind.update(cx, |_this, cx| {
                                    cx.emit(ChatViewEvent::RewindTurn {
                                        chat_id,
                                        turn,
                                        preview,
                                        capabilities: rewind_caps,
                                    });
                                });
                            }) as Rc<dyn Fn(u32, &mut Window, &mut App)>
                        });

                let user_ctx = UserBubbleRenderContext {
                    now_ms: frame_now_ms,
                    show_actions,
                    selection: Some(&sel_ctx),
                    on_hover,
                    on_copy: Some(Rc::clone(&cbs.on_copy_text)),
                    on_rewind,
                    on_open_image: Some(Rc::clone(&cbs.on_open_image)),
                };

                render_user_bubble(user, &user_ctx, pending_images, cx)
            }
            PreparedRow::PlanCard(plan_card) => render_plan_card(plan_card, cx),
            PreparedRow::PlanChip(plan_chip) => render_standalone_plan_chip(
                plan_chip,
                self.expanded_plan_chips.is_open(&plan_chip.key),
                self.expanded_plan_chips.is_mounted(&plan_chip.key),
                self.expanded_plan_chips.initial_open(&plan_chip.key),
                Some(Rc::clone(&cbs.on_toggle_plan_chip)),
                cx,
            ),
            PreparedRow::AssistantMarkdown(assistant) => {
                let md_ctx = MarkdownRenderContext {
                    row_key: assistant.key.as_ref(),
                    workspace_root: self.workspace_root.as_deref(),
                    expanded_code_blocks: &self.expanded_code_blocks,
                    mermaid_code_blocks: &self.mermaid_code_blocks,
                    selection: Some(&sel_ctx),
                    stream_fade: fade_lookup
                        .and_then(|lookup| lookup.params_for(&assistant.item_id)),
                    stable_block_count: assistant.stable_block_count,
                    on_copy_code: Some(Rc::clone(&cbs.on_copy_text)),
                    on_toggle_code_expand: Some(Rc::clone(&cbs.on_toggle_code_expand)),
                    on_toggle_mermaid_code: Some(Rc::clone(&cbs.on_toggle_mermaid_code)),
                    on_open_image: Some(Rc::clone(&cbs.on_open_image)),
                    on_open_mermaid: Some(Rc::clone(&cbs.on_open_mermaid)),
                    on_open_url: Some(Rc::clone(&cbs.on_open_url)),
                };

                let mut body = div().flex().flex_col().gap(px(8.0)).w_full().py(px(4.0));

                if !assistant.blocks.is_empty() {
                    let mut pending_md = MarkdownPendingRequests {
                        highlights: pending_highlights,
                        images: pending_images,
                        mermaid: pending_mermaid,
                    };

                    body = body.child(render_markdown_block_iter(
                        assistant.blocks.iter().map(Arc::as_ref),
                        &md_ctx,
                        &mut pending_md,
                        cx,
                    ));
                }

                if !assistant.images.is_empty() {
                    let gallery_items: Vec<ImageGalleryItem> = assistant
                        .images
                        .iter()
                        .map(ImageGalleryItem::from_blob_ref)
                        .collect();

                    body = body.child(render_inline_image_gallery(
                        &format!("{}-resp", assistant.key),
                        &gallery_items,
                        520.0,
                        360.0,
                        pending_images,
                        Some(&cbs.on_open_image),
                        cx,
                    ));
                }

                body.into_any_element()
            }
            PreparedRow::WorkGroup(work) => {
                let wg_ctx = WorkGroupRenderContext {
                    now_ms: frame_now_ms,
                    workspace_root: self.workspace_root.as_deref(),
                    expanded_groups: &self.expanded_work_groups,
                    expanded_plan_chips: &self.expanded_plan_chips,
                    semantic_groups: &self.semantic_groups,
                    expanded_steps: &self.expanded_tool_steps,
                    expanded_diff_bodies: &self.expanded_diff_bodies,
                    selection: Some(&sel_ctx),
                    stream_fade: fade_lookup,
                    on_toggle_group: Some(Rc::clone(&cbs.on_toggle_work_group)),
                    on_toggle_plan_chip: Some(Rc::clone(&cbs.on_toggle_plan_chip)),
                    on_toggle_semantic_group: Some(Rc::clone(&cbs.on_toggle_semantic_group)),
                    on_toggle_step: Some(Rc::clone(&cbs.on_toggle_tool_step)),
                    on_toggle_diff_body: Some(Rc::clone(&cbs.on_toggle_diff_body)),
                    on_copy_output: Some(Rc::clone(&cbs.on_copy_text)),
                    on_open_file: Some(Rc::clone(&cbs.on_open_file)),
                    on_reveal_file: Some(Rc::clone(&cbs.on_reveal_file)),
                    on_open_image: Some(Rc::clone(&cbs.on_open_image)),
                };

                render_work_group(work, &wg_ctx, pending_highlights, pending_images, cx)
            }
            PreparedRow::TurnFooter(footer) => {
                let show_actions =
                    active_target.as_ref() == Some(&MessageActionTarget::AgentTurn(footer.turn));

                let footer_ctx = TurnFooterRenderContext {
                    now_ms: frame_now_ms,
                    workspace_root: self.workspace_root.as_deref(),
                    show_actions,
                    expanded_diff_footers: &self.expanded_diff_footers,
                    expanded_diff_file_lists: &self.expanded_diff_file_lists,
                    expanded_diff_files: &self.expanded_diff_files,
                    expanded_diff_bodies: &self.expanded_diff_bodies,
                    on_toggle_footer: Some(Rc::clone(&cbs.on_toggle_diff_footer)),
                    on_review_footer: Some(Rc::clone(&cbs.on_review_diff_footer)),
                    on_show_all_files: Some(Rc::clone(&cbs.on_show_all_diff_files)),
                    on_toggle_file: Some(Rc::clone(&cbs.on_toggle_diff_file)),
                    on_toggle_diff_body: Some(Rc::clone(&cbs.on_toggle_diff_body)),
                    on_copy: Some(Rc::clone(&cbs.on_copy_text)),
                    on_open_file: Some(Rc::clone(&cbs.on_open_file)),
                    on_reveal_file: Some(Rc::clone(&cbs.on_reveal_file)),
                    on_fork: (!self.compact_subagent_mode).then(|| Rc::clone(&cbs.on_fork_turn)),
                };

                render_turn_footer(footer, &footer_ctx, pending_highlights, cx)
            }
            PreparedRow::TurnInterrupted(interrupted) => {
                render_turn_interrupted_row(interrupted, cx)
            }
            PreparedRow::Notice(notice) => render_notice_row(notice, Some(&sel_ctx), cx),
            PreparedRow::QuestionAnswer(qa) => render_question_answer_row(qa, Some(&sel_ctx), cx),
            PreparedRow::SubagentGroup(group) => {
                let sub_ctx = SubagentCardRenderContext {
                    now_ms: frame_now_ms,
                    workspace_root: self.workspace_root.as_deref(),
                    attention_subagents: &self.attention_subagents,
                    expanded_groups: &self.expanded_subagent_groups,
                    expanded_cards: &self.expanded_subagent_cards,
                    expanded_code_blocks: &self.expanded_code_blocks,
                    mermaid_code_blocks: &self.mermaid_code_blocks,
                    on_toggle_group: Some(Rc::clone(&cbs.on_toggle_subagent_group)),
                    on_toggle_card: Some(Rc::clone(&cbs.on_toggle_subagent_card)),
                    on_open_subagent: Some(Rc::clone(&cbs.on_open_subagent)),
                    on_stop_subagent: Some(Rc::clone(&cbs.on_stop_subagent)),
                    on_copy_code: Some(Rc::clone(&cbs.on_copy_text)),
                    on_toggle_code_expand: Some(Rc::clone(&cbs.on_toggle_code_expand)),
                    on_toggle_mermaid_code: Some(Rc::clone(&cbs.on_toggle_mermaid_code)),
                    on_open_url: Some(Rc::clone(&cbs.on_open_url)),
                };

                let mut pending_md = MarkdownPendingRequests {
                    highlights: pending_highlights,
                    images: pending_images,
                    mermaid: pending_mermaid,
                };

                render_subagent_group_row(group, &sub_ctx, &mut pending_md, cx)
            }
            PreparedRow::BackgroundTaskGroup(group) => {
                let bg_ctx = BackgroundTaskCardRenderContext {
                    now_ms: frame_now_ms,
                    workspace_root: self.workspace_root.as_deref(),
                    expanded_entries: &self.expanded_background_tasks,
                    loaded_outputs: &self.bg_task_outputs,
                    loading_outputs: &self.loading_bg_task_outputs,
                    on_toggle_entry: Some(Rc::clone(&cbs.on_toggle_background_task_entry)),
                    on_open_task: Some(Rc::clone(&cbs.on_open_background_task)),
                    on_stop_task: Some(Rc::clone(&cbs.on_stop_background_task)),
                    on_copy_text: Some(Rc::clone(&cbs.on_copy_text)),
                };

                render_background_task_group_row(group, &bg_ctx, cx)
            }
            PreparedRow::Artifact(artifact) => {
                let data = PlanArtifactCardData {
                    artifact_id: artifact.artifact_id.clone(),
                    artifact_kind: artifact.artifact_kind,
                    title: artifact.title.clone(),
                    summary: artifact.summary.clone(),
                    path: artifact.path.clone(),
                    request_feedback: artifact.request_feedback,
                    status: artifact.status,
                };

                let chat_id_proceed = self.chat_id.clone();
                let artifact_id_proceed = artifact.artifact_id.clone();
                let title_proceed = artifact.title.clone();
                let path_proceed = artifact.path.clone();
                let entity_proceed = entity.clone();

                let on_proceed: Option<ArtifactActionHandler> =
                    Some(Rc::new(move |_window: &mut Window, cx: &mut App| {
                        let chat_id = chat_id_proceed.clone();
                        let artifact_id = artifact_id_proceed.clone();
                        let title = title_proceed.clone();
                        let path = path_proceed.clone();

                        entity_proceed.update(cx, |_this, cx| {
                            cx.emit(ChatViewEvent::ProceedArtifact {
                                chat_id,
                                artifact_id,
                                title,
                                path,
                            });
                        });
                    }));

                let chat_id_open = self.chat_id.clone();
                let title_open = artifact.title.clone();
                let path_open = artifact.path.clone();
                let entity_open = entity.clone();

                let on_open: Option<ArtifactActionHandler> = artifact.path.as_ref().map(|_| {
                    Rc::new(move |_window: &mut Window, cx: &mut App| {
                        let chat_id = chat_id_open.clone();
                        let title = title_open.clone();
                        let path = path_open.clone();

                        entity_open.update(cx, |_this, cx| {
                            cx.emit(ChatViewEvent::OpenArtifact {
                                chat_id,
                                title,
                                path,
                            });
                        });
                    }) as ArtifactActionHandler
                });

                PlanArtifactCard::new(artifact.key.clone(), data)
                    .variant(ArtifactCardVariant::Card)
                    .on_proceed(on_proceed)
                    .on_open(on_open)
                    .into_any_element()
            }
            PreparedRow::PendingStatus(status) => {
                if status.waiting_approval {
                    let theme = cx.theme();

                    let (icon, label, color) = if status.waiting_input {
                        (IconName::Info, tr!(cx, "chat.waiting_input"), theme.accent)
                    } else {
                        (
                            IconName::Shield,
                            tr!(cx, "chat.phase_waiting_approval"),
                            theme.warn,
                        )
                    };

                    div()
                        .flex()
                        .items_center()
                        .gap(px(5.0))
                        .min_h(px(24.0))
                        .my(px(6.0))
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(color)
                        .child(Icon::new(icon).size(px(13.0)).color(color))
                        .child(label)
                        .into_any_element()
                } else {
                    let label = if status.stopping {
                        tr!(cx, "chat.stopping")
                    } else if let Some(custom) = &status.label {
                        custom.clone()
                    } else if let Some(started_at) = status.started_at_ms {
                        let duration =
                            format_elapsed_duration(frame_now_ms.saturating_sub(started_at));

                        tr!(cx, "chat.working_for", duration = duration)
                    } else {
                        tr!(cx, "chat.working")
                    };

                    div()
                        .flex()
                        .items_center()
                        .min_h(px(24.0))
                        .my(px(6.0))
                        .child(
                            ShimmerText::new(status.key.clone(), label)
                                .active(true)
                                .font_size(px(13.0)),
                        )
                        .into_any_element()
                }
            }
        };

        let mut column = div().w_full().mx_auto();

        if let Some(max_w) = chat_max_width_px(self.chat_width) {
            column = column.max_w(px(max_w));
        }

        let column_el: AnyElement = if let Some((row_key, turn)) = agent_hover_target {
            let hover_entity = entity.clone();
            let hover_key = row_key.clone();

            column
                .id(SharedString::from(format!("agent-hover-{row_key}")))
                .on_hover(move |hovered, _window, cx| {
                    hover_entity.update(cx, |this, cx| {
                        this.set_message_row_hover(
                            hover_key.clone(),
                            MessageActionTarget::AgentTurn(turn),
                            *hovered,
                            cx,
                        );
                    });
                })
                .child(content)
                .into_any_element()
        } else {
            column.child(content).into_any_element()
        };

        let mut wrapper = div().w_full().px(px(24.0)).child(column_el);

        let record_plan_card = matches!(row.as_ref(), PreparedRow::PlanCard(_));
        let record_active_subagent = !self.compact_subagent_mode
            && matches!(
                row.as_ref(),
                PreparedRow::SubagentGroup(group)
                    if group
                        .entries
                        .iter()
                        .any(|entry| entry.summary.status.is_active())
            );
        let record_minimap_row = self.minimap_turns.len() >= MINIMAP_MIN_TURNS;

        if record_plan_card || record_active_subagent || record_minimap_row {
            let probe = Rc::clone(&self.frame_probe);

            wrapper = wrapper.relative().child(
                canvas(
                    move |bounds, _window, _cx| {
                        let mut probe = probe.borrow_mut();

                        if record_plan_card {
                            probe.plan_card_bounds = Some(bounds);
                        }

                        if record_active_subagent {
                            probe.active_subagent_bounds.push(bounds);
                        }

                        if record_minimap_row {
                            probe.row_bounds.push((
                                index,
                                f32::from(bounds.top()),
                                f32::from(bounds.bottom()),
                            ));
                        }
                    },
                    |_bounds, _state, _window, _cx| {},
                )
                .absolute()
                .inset_0(),
            );
        }

        wrapper.into_any_element()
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
            let mut empty = div()
                .id("chat-view-empty")
                .relative()
                .flex()
                .flex_col()
                .size_full()
                .px(px(24.0))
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

            return empty
                .child(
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
                )
                .into_any_element();
        }

        let list_entity = entity.clone();
        let frame_now_ms = now_ms();

        let transcript_list = list(self.list_state.clone(), move |ix, _window, cx| {
            let mut pending_highlights = Vec::new();
            let mut pending_images = Vec::new();
            let mut pending_mermaid = Vec::new();

            let element = list_entity.read(cx).render_row(
                ix,
                frame_now_ms,
                list_entity.clone(),
                &mut pending_highlights,
                &mut pending_images,
                &mut pending_mermaid,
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

            element
        })
        .size_full()
        .pt(px(LIST_PADDING_TOP_PX))
        .pb(px(LIST_PADDING_BOTTOM_PX));

        let mut container = div()
            .id("chat-view-container")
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
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                this.handle_key_down(event, cx);
            }))
            .on_scroll(cx.listener(|this, _event: &ScrollEvent, _window, cx| {
                this.scrolling_to_bottom = false;

                this.clear_pinned_jump();
                this.dismiss_floating_menus(cx);
            }))
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                if !*hovered {
                    this.clear_hovered_message_row(cx);
                }
            }));

        if let Some(family) = theme.chat_font_family.clone() {
            container = container.font_family(family);
        }

        let track_minimap = self.minimap_turns.len() >= MINIMAP_MIN_TURNS;

        {
            let reset_probe = Rc::clone(&self.frame_probe);
            let reset_selection = Rc::clone(&self.selection_registry);

            container = container.child(
                canvas(
                    move |_bounds, _window, _cx| {
                        reset_selection.borrow_mut().clear();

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
            let list_handle = self.list_state.clone();
            let weak_probe = cx.weak_entity();

            container = container.child(
                canvas(
                    move |viewport_bounds, _window, cx| {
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
                                    Arc::clone(&view.minimap_turns),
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

        container = container.child(
            Scrollbar::for_list(self.list_state.clone())
                .list_vertical_padding(px(LIST_VERTICAL_PADDING_PX))
                .auto_hide(Scrollbar::DEFAULT_AUTO_HIDE_DELAY),
        );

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
            let mut btn_surface = theme.bg_popover;

            btn_surface.a = 1.0;

            let mut hover_bg = blend_hsla(
                btn_surface,
                theme.fg_primary,
                if theme.is_dark() { 0.08 } else { 0.04 },
            );

            hover_bg.a = 1.0;

            container = container.child(
                div()
                    .absolute()
                    .bottom(px(12.0))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .id("chat-scroll-to-bottom")
                            .debug_selector(|| "chat-scroll-to-bottom".to_string())
                            .relative()
                            .occlude()
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap(px(6.0))
                            .h(px(30.0))
                            .px(px(12.0))
                            .rounded_full()
                            .border_1()
                            .border_color(theme.border_strong)
                            .bg(btn_surface)
                            .shadow(theme.shadow_glass.clone())
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover_bg))
                            .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(cx.listener(|this, _event: &ClickEvent, _window, cx| {
                                this.scroll_to_bottom(cx);

                                cx.emit(ChatViewEvent::FocusComposer);
                            }))
                            .child(SurfaceRim::specular_top(
                                px(15.0),
                                theme.surface_specular_top,
                            ))
                            .child(
                                Icon::new(IconName::ArrowDown)
                                    .size(px(13.0))
                                    .color(theme.fg_secondary),
                            )
                            .child(tr!(cx, "chat.scroll_to_bottom")),
                    ),
            );
        }

        if let Some(menu_pos) = self.selection_context_menu
            && let Some(selection) = &self.selection
            && !selection.is_collapsed()
        {
            let (selected_text, detected, in_shell_block) =
                self.resolve_selection_snapshot(selection);

            if !selected_text.trim().is_empty() {
                let (detected, callbacks) =
                    self.build_selection_menu_payload(selected_text, detected, in_shell_block, cx);

                let expected_epoch = self.selection_context_menu_epoch;
                let entity_dismiss = cx.entity().clone();

                let on_dismiss = Rc::new(move |_window: &mut Window, cx: &mut App| {
                    entity_dismiss.update(cx, |this, cx| {
                        this.dismiss_selection_context_menu_if_epoch(expected_epoch, cx);
                    });
                });

                container = container.child(render_selection_context_menu(
                    menu_pos,
                    expected_epoch,
                    detected.as_ref(),
                    callbacks,
                    on_dismiss,
                    cx,
                ));
            }
        } else if self.selection_menu_open
            && let Some(selection) = &self.selection
            && !selection.is_collapsed()
        {
            let (selected_text, detected, in_shell_block) =
                self.resolve_selection_snapshot(selection);

            if !selected_text.trim().is_empty()
                && let Some(anchor_bounds) = self
                    .selection_registry
                    .borrow()
                    .selection_anchor_bounds(selection)
            {
                let (detected, callbacks) =
                    self.build_selection_menu_payload(selected_text, detected, in_shell_block, cx);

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

        if let Some(link_state) = &self.link_menu {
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
                    }) as Rc<dyn Fn(&mut Window, &mut App)>)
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
                    }) as Rc<dyn Fn(&mut Window, &mut App)>)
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

            let expected_epoch = self.link_menu_epoch;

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
                        this.dismiss_link_menu_if_epoch(expected_epoch, cx);
                    });
                }),
            };

            let viewport_bounds = self.frame_probe.borrow().viewport_bounds;

            container =
                container.child(render_link_menu(link_state, viewport_bounds, callbacks, cx));
        }

        container.into_any_element()
    }
}

fn render_notice_row(
    notice: &NoticeRow,
    selection: Option<&SelectionRenderContext<'_>>,
    cx: &App,
) -> AnyElement {
    if notice.notice_kind == NoticeKind::ContextCompacted {
        return render_transcript_divider(
            format!("context-compacted:{}", notice.key),
            tr!(cx, "chat.context_compacted"),
            cx,
        );
    }

    let theme = cx.theme();

    let (icon, fg, bg) = match notice.level {
        NoticeLevel::Info => (IconName::Info, theme.fg_secondary, theme.bg_control),
        NoticeLevel::Warning => (IconName::TriangleAlert, theme.warn, theme.warn_soft),
        NoticeLevel::Error => (IconName::CircleAlert, theme.danger, theme.danger_soft),
    };

    let msg_el: AnyElement = if !notice.message.is_empty()
        && let Some(sel_ctx) = selection
    {
        sel_ctx
            .wrap_text(
                StyledText::new(notice.message.clone()),
                notice.message.clone(),
                Vec::new(),
                None,
            )
            .into_any_element()
    } else {
        notice.message.clone().into_any_element()
    };

    div()
        .flex()
        .items_start()
        .gap(px(8.0))
        .w_full()
        .my(px(6.0))
        .px(px(12.0))
        .py(px(8.0))
        .rounded(px(10.0))
        .bg(bg)
        .text_size(px(12.5))
        .line_height(px(18.0))
        .text_color(fg)
        .child(
            div()
                .pt(px(2.0))
                .child(Icon::new(icon).size(px(14.0)).color(fg)),
        )
        .child(div().flex_1().min_w_0().child(msg_el))
        .into_any_element()
}

fn render_question_answer_row(
    qa: &QuestionAnswerRow,
    selection: Option<&SelectionRenderContext<'_>>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let chat_size = theme.typography.chat_font_size;
    let chat_line_height = px(chat_size * theme.typography.chat_line_height);
    let has_entries = !qa.entries.is_empty();

    let header_title: SharedString = if has_entries {
        if qa.entries.len() == 1 {
            tr!(cx, "prompt.questions_count_one")
        } else {
            tr!(cx, "prompt.questions_count", count = qa.entries.len())
        }
    } else {
        qa.title
            .clone()
            .unwrap_or_else(|| tr!(cx, "prompt.question_title"))
    };

    let outcome_label = match qa.outcome {
        QuestionAnswerOutcome::Answered => tr!(cx, "prompt.outcome_answered"),
        QuestionAnswerOutcome::Accepted => tr!(cx, "prompt.outcome_accepted"),
        QuestionAnswerOutcome::Declined => tr!(cx, "prompt.outcome_declined"),
        QuestionAnswerOutcome::Cancelled => tr!(cx, "prompt.outcome_cancelled"),
    };

    let show_outcome = !has_entries || qa.outcome != QuestionAnswerOutcome::Answered;

    let mut header = div()
        .debug_selector({
            let key = qa.key.clone();

            move || format!("question-answer-header:{key}")
        })
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .w_full()
        .min_w_0()
        .px(px(8.0))
        .py(px(6.0))
        .text_size(px(12.0))
        .line_height(px(16.0))
        .text_color(theme.fg_secondary)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .flex_1()
                .child(
                    Icon::new(IconName::LiveHelp)
                        .size(px(14.0))
                        .color(theme.fg_secondary.opacity(0.70)),
                )
                .child(div().min_w_0().flex_1().child(header_title)),
        );

    if show_outcome {
        header = header.child(
            div()
                .flex_shrink_0()
                .text_color(theme.fg_muted)
                .child(outcome_label),
        );
    }

    if has_entries {
        header = header.border_b_1().border_color(theme.border_subtle);
    }

    let mut card = div()
        .debug_selector({
            let key = qa.key.clone();

            move || format!("question-answer-card:{key}")
        })
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .mt(px(2.0))
        .mb(px(6.0))
        .rounded(px(12.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_panel)
        .child(header);

    if has_entries {
        let mut list = div().flex().flex_col().w_full().min_w_0();

        for (idx, entry) in qa.entries.iter().enumerate() {
            let mut row = div()
                .debug_selector({
                    let key = qa.key.clone();

                    move || format!("question-answer-entry:{key}:{idx}")
                })
                .flex()
                .flex_col()
                .w_full()
                .min_w_0()
                .gap(px(2.0))
                .p(px(8.0));

            if idx > 0 {
                row = row.border_t_1().border_color(theme.border_subtle);
            }

            if !entry.question.is_empty() {
                let q_el: AnyElement = if let Some(sel_ctx) = selection {
                    sel_ctx
                        .wrap_plain_text(SharedString::from(entry.question.clone()))
                        .into_any_element()
                } else {
                    entry.question.clone().into_any_element()
                };

                row = row.child(
                    div()
                        .debug_selector({
                            let key = qa.key.clone();

                            move || format!("question-answer-q:{key}:{idx}")
                        })
                        .w_full()
                        .min_w_0()
                        .text_size(px(chat_size))
                        .line_height(chat_line_height)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_primary)
                        .child(q_el),
                );
            }

            let (answer_fg, answer_el): (_, AnyElement) = if !entry.answer.is_empty() {
                let a_el: AnyElement = if let Some(sel_ctx) = selection {
                    sel_ctx
                        .wrap_plain_text(SharedString::from(entry.answer.clone()))
                        .into_any_element()
                } else {
                    entry.answer.clone().into_any_element()
                };

                (theme.fg_secondary, a_el)
            } else if entry.skipped == Some(true) {
                (
                    theme.fg_muted,
                    tr!(cx, "prompt.answer_skipped").into_any_element(),
                )
            } else {
                (
                    theme.fg_muted,
                    tr!(cx, "prompt.no_answer_provided").into_any_element(),
                )
            };

            row = row.child(
                div()
                    .debug_selector({
                        let key = qa.key.clone();

                        move || format!("question-answer-a:{key}:{idx}")
                    })
                    .w_full()
                    .min_w_0()
                    .text_size(px(chat_size))
                    .line_height(chat_line_height)
                    .text_color(answer_fg)
                    .child(answer_el),
            );

            list = list.child(row);
        }

        card = card.child(list);
    }

    card.into_any_element()
}

fn render_fork_banner(info: &ForkBannerInfo, entity: Entity<ChatView>, cx: &App) -> AnyElement {
    let theme = cx.theme();

    let parent_label = if info.parent_available {
        info.parent_title
            .as_ref()
            .filter(|title| !title.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| tr!(cx, "chat.default_title"))
    } else {
        tr!(cx, "chat.branched_from_deleted_parent")
    };

    let mut summary_text = div()
        .flex()
        .items_center()
        .min_w_0()
        .flex_1()
        .text_size(px(12.0))
        .line_height(px(18.0))
        .child(
            div()
                .flex_shrink_0()
                .text_color(theme.fg_muted)
                .child(tr!(cx, "chat.branched_from_prefix")),
        )
        .child(
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .font_weight(FontWeight::MEDIUM)
                .text_color(if info.parent_available {
                    theme.fg_primary
                } else {
                    theme.fg_muted
                })
                .child(parent_label),
        );

    if let Some(turn) = info.forked_from_turn {
        summary_text =
            summary_text.child(div().flex_shrink_0().text_color(theme.fg_muted).child(tr!(
                cx,
                "chat.branched_from_turn",
                turn = turn
            )));
    }

    let summary = div()
        .flex()
        .items_center()
        .gap(px(6.0))
        .min_w_0()
        .flex_1()
        .child(
            Icon::new(IconName::GitFork)
                .size(px(13.5))
                .color(theme.accent),
        )
        .child(summary_text);

    let mut banner = div()
        .debug_selector(|| "fork-context-banner".to_owned())
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .w_full()
        .mb(px(10.0))
        .px(px(12.0))
        .py(px(7.0))
        .rounded(px(10.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_control.opacity(0.65))
        .child(summary);

    if info.parent_available {
        let parent_id = info.parent_chat_id.clone();

        banner = banner.child(
            div()
                .id("fork-open-parent-btn")
                .debug_selector(|| "fork-open-parent-btn".to_owned())
                .flex()
                .items_center()
                .gap(px(4.0))
                .flex_shrink_0()
                .px(px(8.0))
                .py(px(3.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .text_size(px(11.5))
                .line_height(px(16.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.accent)
                .hover(|style| style.bg(theme.accent_soft))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(move |_event, _window, cx| {
                    cx.stop_propagation();

                    let target = parent_id.clone();

                    entity.update(cx, |_this, cx| {
                        cx.emit(ChatViewEvent::OpenParentChat(target));
                    });
                })
                .child(
                    Icon::new(IconName::ArrowLeft)
                        .size(px(12.0))
                        .color(theme.accent),
                )
                .child(tr!(cx, "chat.open_parent")),
        );
    }

    banner.into_any_element()
}

fn render_fork_boundary(cx: &App) -> AnyElement {
    let theme = cx.theme();

    div()
        .debug_selector(|| "fork-boundary-divider".to_owned())
        .flex()
        .items_center()
        .gap(px(10.0))
        .w_full()
        .my(px(12.0))
        .child(div().flex_1().h(px(1.0)).bg(theme.border_subtle))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(5.0))
                .flex_shrink_0()
                .px(px(10.0))
                .py(px(3.0))
                .rounded_full()
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_panel)
                .text_size(px(11.0))
                .line_height(px(15.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_muted)
                .child(
                    Icon::new(IconName::GitFork)
                        .size(px(11.5))
                        .color(theme.accent),
                )
                .child(tr!(cx, "chat.branched_here")),
        )
        .child(div().flex_1().h(px(1.0)).bg(theme.border_subtle))
        .into_any_element()
}

fn render_transcript_divider(
    debug_selector: String,
    label: impl Into<SharedString>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();

    div()
        .debug_selector(move || debug_selector.clone())
        .flex()
        .items_center()
        .gap(px(10.0))
        .w_full()
        .my(px(10.0))
        .child(div().flex_1().h(px(1.0)).bg(theme.border_subtle))
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(11.5))
                .line_height(px(16.0))
                .text_color(theme.fg_muted)
                .child(label.into()),
        )
        .child(div().flex_1().h(px(1.0)).bg(theme.border_subtle))
        .into_any_element()
}

fn render_turn_interrupted_row(row: &TurnInterruptedRow, cx: &App) -> AnyElement {
    render_transcript_divider(
        format!("turn-interrupted:{}", row.key),
        tr!(cx, "chat.interrupted"),
        cx,
    )
}

fn latest_message_action_index(rows: &[Arc<PreparedRow>]) -> Option<usize> {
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
    match chat_width {
        ChatWidthPreference::Comfortable => Some(CHAT_WIDTH_COMFORTABLE_PX as f32),
        ChatWidthPreference::Wide => Some(CHAT_WIDTH_WIDE_PX as f32),
        ChatWidthPreference::Full => None,
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}
