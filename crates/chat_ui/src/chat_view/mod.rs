//! Virtualized conversation transcript pane backed by a single GPUI `ListState`.

mod callbacks;
mod delta_sync;
mod disclosures;
mod find_controller;
mod row_renderer;
mod selection_controller;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::mem::size_of;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, AnyWindowHandle, App, AppContext, Bounds, ClickEvent, Context, Div, Entity,
    EntityId, EventEmitter, FocusHandle, Focusable, FollowMode, InteractiveElement, IntoElement,
    KeyDownEvent, ListAlignment, ListOffset, ListState, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render, ScrollDelta, ScrollEvent,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Task, WeakEntity, Window,
    canvas, div, list, px,
};
use nmd_base::format::truncate_chars_plain;
use nmd_base::id::{BackgroundTaskId, ChatId, SubagentId, TranscriptItemId};
use nmd_base::now_ms;
use nmd_chat_core::{TranscriptStreamKey, TranscriptWindow, format_assistant_reply_preview};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::{
    ChatPhase, ChatTurnMetrics, OutlineEntry, RewindCapabilities, ToolDiff, TranscriptItem,
    UserMessageItem, ViewCursor, ViewSlots,
};
use nmd_protocol::state::{ChatWidthPreference, FrameRateLimit};
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, EdgeFadeMask, FloatingScrollPill, ListScrollbarView,
    PaneSlot, RenderCounter, SCROLLBAR_TRACK_WIDTH, STREAM_FADE_SETTLE_GRACE_MS, Scrollbar,
    Spinner, StreamFadeItemState, StreamFadeStateStore, StyledExt, Theme, h_stack,
    should_show_scroll_to_bottom_with_padding, text_el, v_flex,
};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use self::callbacks::ChatRowCallbacks;
use self::find_controller::ChatFindState;
use self::row_renderer::render_fork_banner;
use crate::background_task_card::BackgroundTaskOutputState;
use crate::cache_util::{
    PendingAssetQueues, has_cached_media_bitmaps, prune_owner_media_pins_outside_range,
    release_owner_media_pins, with_media_pin_row,
};
use crate::diff_theme::DiffThemeColors;
use crate::grouper::{
    ForkBannerInfo, PendingStatusInput, PreparedRow, PreparsedHistoryItems, TranscriptGrouper,
    WorkStep,
};
use crate::html_frame::{HtmlDocumentLoader, release_owner_html_previews, sync_html_webview_theme};
use crate::image_cache::{
    ImageActionNotice, ImageByteLoader, ImageContextMenuRequest, ImageGalleryItem,
    ImageLightboxRequest, ImageSourceRef, default_image_save_dir, flush_pending_image_gpu_drops,
    load_gpui_image_for_clipboard, load_raw_image_bytes, resolve_local_image_gallery_item,
    spawn_copy_image_to_clipboard, spawn_save_image_with_prompt, suggested_image_filename,
};
use crate::markdown::TableColWidths;
use crate::math::flush_pending_math_gpu_drops;
use crate::mermaid::{MermaidLightboxRequest, flush_pending_mermaid_gpu_drops};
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

pub const HISTORY_PREFETCH_THRESHOLD_PX: f32 = 800.0;
const LIST_OVERDRAW_PX: f32 = 400.0;
const LIST_PADDING_TOP_PX: f32 = 12.0;
const LIST_PADDING_BOTTOM_PX: f32 = 20.0;
const LIST_VERTICAL_PADDING_PX: f32 = LIST_PADDING_TOP_PX + LIST_PADDING_BOTTOM_PX;
const SCROLL_TO_BOTTOM_THRESHOLD_PX: f32 = LIST_PADDING_BOTTOM_PX + 4.0;
const DRAG_SELECTION_THRESHOLD_PX: f32 = 3.0;
const AUTO_SCROLL_EDGE_PX: f32 = 28.0;
const AUTO_SCROLL_STEP_PX: f32 = 16.0;

/// L2 detail payload applied onto an L1-compacted `TranscriptItem` inside `ChatView`.
#[derive(Clone, Debug)]
pub struct LoadedItemDetail {
    pub item_id: TranscriptItemId,
    pub input_text: Option<Arc<str>>,
    pub output_text: Option<Arc<str>>,
    pub diffs: Option<Vec<ToolDiff>>,
    pub thought_text: Option<String>,
    pub text: Option<String>,
}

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
        request_epoch: u64,
    },
    LoadItemDetails {
        chat_id: ChatId,
        subagent_id: Option<SubagentId>,
        item_ids: Vec<TranscriptItemId>,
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

/// Summary returned after applying a batch of `ChatDelta` updates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeltaApplySummary {
    pub items_changed: bool,
    pub phase_changed: bool,
    pub title_changed: bool,
    pub composer_slots_changed: bool,
    pub revision_gap: bool,
}

/// Sealed history page with stream, epoch, and cursor metadata for validated prepending.
pub struct PreparsedHistoryPage {
    pub stream: TranscriptStreamKey,
    pub request_epoch: u64,
    pub expected_before_seq: usize,
    pub start_seq: usize,
    pub has_more_before: bool,
    pub total_items: usize,
    pub prepared: PreparsedHistoryItems,
}

/// Consolidated per-frame bounds probe populated by row canvases and read once after list layout.
#[derive(Default)]
pub(super) struct FrameLayoutProbe {
    pub(super) plan_card_bounds: Option<Bounds<Pixels>>,
    pub(super) active_subagent_bounds: Vec<Bounds<Pixels>>,
    pub(super) row_bounds: Vec<(usize, f32, f32)>,
    pub(super) viewport_bounds: Bounds<Pixels>,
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
pub(super) struct CachedSelectionMeta {
    pub(super) selection: TranscriptSelection,
    pub(super) rows_generation: u64,
    pub(super) has_text: bool,
    pub(super) detected: Option<DetectedTarget>,
    pub(super) in_shell_block: bool,
}

/// Mutually-exclusive floating popup menu owned by `ChatView`.
pub(super) enum TranscriptPopupMenu {
    SelectionContext(Point<Pixels>),
    Link(LinkMenuState),
    ImageContext(ImageContextMenuState),
}

/// Transcript item window, grouper, view slots, and optimistic turn tracking.
pub(super) struct TranscriptStore {
    pub(super) grouper: TranscriptGrouper,
    pub(super) window: TranscriptWindow,
    pub(super) item_versions: Vec<u64>,
    pub(super) next_item_version: u64,
    pub(super) pending_user_messages: Vec<UserMessageItem>,
    pub(super) pending_user_min_seqs: Vec<usize>,
    pub(super) pending_status_label: Option<SharedString>,
    pub(super) optimistic_turn_started_at_ms: Option<u64>,
    pub(super) optimistic_previous_phase: Option<ChatPhase>,
    pub(super) next_optimistic_seq: u64,
    pub(super) attention_subagents: HashSet<SubagentId>,
    pub(super) latest_activity_at_ms: Option<u64>,
    pub(super) fork_info: Option<ForkBannerInfo>,
}

impl TranscriptStore {
    pub(super) fn new(stream: TranscriptStreamKey) -> Self {
        Self {
            grouper: TranscriptGrouper::default(),
            window: TranscriptWindow::new(stream, ViewSlots::default(), false),
            item_versions: Vec::new(),
            next_item_version: 0,
            pending_user_messages: Vec::new(),
            pending_user_min_seqs: Vec::new(),
            pending_status_label: None,
            optimistic_turn_started_at_ms: None,
            optimistic_previous_phase: None,
            next_optimistic_seq: 0,
            attention_subagents: HashSet::new(),
            latest_activity_at_ms: None,
            fork_info: None,
        }
    }

    pub(super) fn alloc_item_version(&mut self) -> u64 {
        self.next_item_version = self.next_item_version.wrapping_add(1).max(1);
        self.next_item_version
    }

    pub(super) fn bump_item_version_at(&mut self, idx: usize) {
        if idx < self.window.items().len() {
            let next_ver = self.alloc_item_version();
            if let Some(slot) = self.item_versions.get_mut(idx) {
                *slot = next_ver;
            }
        }
    }

    pub(super) fn has_more_history(&self) -> bool {
        self.window.has_older_items()
    }

    pub(super) fn is_turn_active(&self) -> bool {
        self.pending_status_label.is_some()
            || !self.pending_user_messages.is_empty()
            || self.window.slots().phase.is_working()
    }

    pub(super) fn rebuild_attention_subagents(&mut self) {
        self.attention_subagents = self.window.slots().attention_subagent_ids();
    }

    pub(super) fn push_pending_user_message(&mut self, item: UserMessageItem, min_abs_seq: usize) {
        self.pending_user_messages.push(item);
        self.pending_user_min_seqs.push(min_abs_seq);
    }

    pub(super) fn remove_pending_user_by_id(&mut self, item_id: &TranscriptItemId) -> bool {
        let before = self.pending_user_messages.len();
        let mut idx = 0;

        while idx < self.pending_user_messages.len() {
            if &self.pending_user_messages[idx].id == item_id {
                self.pending_user_messages.remove(idx);
                self.pending_user_min_seqs.remove(idx);
            } else {
                idx += 1;
            }
        }

        self.pending_user_messages.len() != before
    }

    /// Acknowledges at most one optimistic user message whose recorded submission baseline
    /// `min_abs_seq` is at or before `arrived_abs_seq`, advancing remaining entries past
    /// `arrived_abs_seq` so one message cannot acknowledge duplicate submissions.
    pub(super) fn clear_acknowledged_pending_at(
        &mut self,
        arrived_abs_seq: usize,
        arrived_user_text: &str,
    ) {
        let arrived_trimmed = arrived_user_text.trim();

        if let Some(pos) = self
            .pending_user_messages
            .iter()
            .zip(self.pending_user_min_seqs.iter())
            .position(|(pending, &min_seq)| {
                arrived_abs_seq >= min_seq && pending.text.trim() == arrived_trimmed
            })
        {
            self.pending_user_messages.remove(pos);
            self.pending_user_min_seqs.remove(pos);
            self.pending_status_label = None;

            let next_min = arrived_abs_seq.saturating_add(1);

            for min_seq in &mut self.pending_user_min_seqs {
                *min_seq = (*min_seq).max(next_min);
            }
        }
    }

    /// Reconciles pending optimistic user messages against all user items currently in the window.
    pub(super) fn acknowledge_pending_from_window(&mut self) {
        if self.pending_user_messages.is_empty() {
            return;
        }

        let start_index = self.window.cursor().start_index;
        let mut arrived = Vec::new();

        for (local_idx, item) in self.window.items().iter().enumerate() {
            if let TranscriptItem::UserMessage(user) = item {
                arrived.push((start_index.saturating_add(local_idx), user.text.clone()));
            }
        }

        for (abs_seq, text) in arrived {
            if self.pending_user_messages.is_empty() {
                break;
            }
            self.clear_acknowledged_pending_at(abs_seq, &text);
        }
    }

    pub(super) fn effective_turn_started_at_ms(&self) -> Option<u64> {
        self.window
            .slots()
            .active_turn_started_at_ms
            .or(self.optimistic_turn_started_at_ms)
            .or_else(|| {
                self.window
                    .items()
                    .last()
                    .map(TranscriptItem::created_at_ms)
            })
    }

    pub(super) fn active_pending_status(&self) -> Option<PendingStatusInput> {
        if !self.is_turn_active() {
            return None;
        }

        let slots = self.window.slots();

        let waiting_input = slots.first_blocking_question().is_some()
            || slots
                .pending_url_elicitations
                .as_ref()
                .is_some_and(|list| !list.is_empty());

        let waiting_approval = slots.phase == ChatPhase::AwaitingPermission
            || !slots.pending_permissions.is_empty()
            || waiting_input;

        Some(PendingStatusInput {
            label: self.pending_status_label.clone(),
            started_at_ms: self.effective_turn_started_at_ms(),
            stopping: slots.phase == ChatPhase::Cancelling,
            waiting_approval,
            waiting_input,
        })
    }
}

/// Derived row-lookup indices, hover/action target state, and row generation counters.
#[derive(Default)]
pub(super) struct RowIndexCache {
    pub(super) hovered_message_row: Option<(SharedString, MessageActionTarget)>,
    pub(super) row_index_by_key: FxHashMap<SharedString, usize>,
    pub(super) turns_with_footer: FxHashSet<u32>,
    pub(super) user_seq_by_id: FxHashMap<TranscriptItemId, usize>,
    pub(super) changed_file_count: Cell<Option<usize>>,
    pub(super) rows_generation: u64,
    pub(super) find_content_generation: u64,
    pub(super) inline_plan_row_index: Option<usize>,
    pub(super) active_subagent_row_indices: SmallVec<[usize; 4]>,
    pub(super) active_action_target: Option<MessageActionTarget>,
}

impl RowIndexCache {
    pub(super) fn bump_rows_generation(&mut self) {
        self.rows_generation = self.rows_generation.wrapping_add(1);
    }

    pub(super) fn bump_content_generations(&mut self) {
        self.rows_generation = self.rows_generation.wrapping_add(1);
        self.find_content_generation = self.find_content_generation.wrapping_add(1);
    }

    pub(super) fn sync_user_seq_from(
        &mut self,
        items: &[TranscriptItem],
        start_index: usize,
        from_local_idx: usize,
    ) {
        for (offset, item) in items[from_local_idx..].iter().enumerate() {
            if let TranscriptItem::UserMessage(user) = item {
                self.user_seq_by_id
                    .insert(user.id.clone(), start_index + from_local_idx + offset);
            }
        }
    }

    pub(super) fn target_has_actions(
        &self,
        grouper: &TranscriptGrouper,
        target: &MessageActionTarget,
    ) -> bool {
        match target {
            MessageActionTarget::User(key) => self
                .row_index_by_key
                .get(key)
                .and_then(|&idx| grouper.get(idx))
                .is_some_and(|row| {
                    matches!(
                        row.as_ref(),
                        PreparedRow::UserMessage(user)
                            if !user.text.is_empty() || user.created_at_ms > 0
                    )
                }),
            MessageActionTarget::AgentTurn(turn) => self.turns_with_footer.contains(turn),
        }
    }

    pub(super) fn compute_active_action_target(
        &self,
        grouper: &TranscriptGrouper,
    ) -> Option<MessageActionTarget> {
        self.hovered_message_row
            .as_ref()
            .map(|(_, target)| target)
            .filter(|target| self.target_has_actions(grouper, target))
            .cloned()
    }

    pub(super) fn refresh(&mut self, grouper: &TranscriptGrouper) {
        let rows = grouper.rows();
        self.bump_content_generations();
        self.row_index_by_key.clear();
        self.row_index_by_key.reserve(rows.len());
        self.turns_with_footer.clear();
        self.inline_plan_row_index = None;
        self.active_subagent_row_indices.clear();

        for (idx, row) in rows.iter().enumerate() {
            self.row_index_by_key.insert(row.key().clone(), idx);

            match row.as_ref() {
                PreparedRow::PlanCard(_) if self.inline_plan_row_index.is_none() => {
                    self.inline_plan_row_index = Some(idx);
                }
                PreparedRow::SubagentGroup(group)
                    if group.entries.iter().any(|e| e.summary.status.is_active()) =>
                {
                    self.active_subagent_row_indices.push(idx);
                }
                PreparedRow::TurnFooter(footer) => {
                    self.turns_with_footer.insert(footer.turn);
                }
                _ => {}
            }
        }

        self.active_action_target = self.compute_active_action_target(grouper);
    }
}

/// Per-row and per-block collapsible disclosure, toggle, and table-width state.
#[derive(Default)]
pub(super) struct DisclosureStore {
    pub(super) animated: AnimatedDisclosureSet,
    pub(super) bg_task_outputs: HashMap<BackgroundTaskId, BackgroundTaskOutputState>,
    pub(super) markdown_view_toggles: HashSet<SharedString>,
    pub(super) table_col_widths: FxHashMap<SharedString, TableColWidths>,
    pub(super) in_flight_detail_loads: FxHashSet<TranscriptItemId>,
}

/// Scroll chrome, dock indicators, minimap state, history pagination, and layout probes.
#[derive(Default)]
pub(super) struct ViewportState {
    pub(super) show_scroll_to_bottom: bool,
    pub(super) scrolling_to_bottom: bool,
    pub(super) show_top_fade: bool,
    pub(super) plan_docked: bool,
    pub(super) subagents_docked: bool,
    pub(super) outline_entries: Vec<OutlineEntry>,
    pub(super) minimap_preview_cache: MinimapPreviewCache,
    pub(super) minimap_turns: Rc<[MinimapTurn]>,
    pub(super) active_turn_index: Option<usize>,
    pub(super) pinned_jump_turn: Option<usize>,
    pub(super) minimap_left_gutter_px: f32,
    pub(super) minimap_viewport_height_px: f32,
    pub(super) loading_older_history_epoch: Option<u64>,
    pub(super) frame_probe: Rc<RefCell<FrameLayoutProbe>>,
    pub(super) external_scrollbar_view: Option<EntityId>,
    pub(super) last_scrollbar_sync: Rc<Cell<(u32, u32)>>,
}

impl ViewportState {
    pub(super) fn new() -> Self {
        Self {
            minimap_left_gutter_px: 80.0,
            minimap_viewport_height_px: 640.0,
            frame_probe: Rc::new(RefCell::new(FrameLayoutProbe {
                row_bounds: Vec::with_capacity(32),
                ..FrameLayoutProbe::default()
            })),
            ..Self::default()
        }
    }

    pub(super) fn is_loading_older_history(&self) -> bool {
        self.loading_older_history_epoch.is_some()
    }

    pub(super) fn reset_to_tail(&mut self, list_state: &ListState) {
        list_state.set_follow_mode(FollowMode::Tail);
        self.show_scroll_to_bottom = false;
        self.scrolling_to_bottom = false;
        self.pinned_jump_turn = None;
    }

    pub(super) fn minimap_sync_state(&self) -> MinimapSyncState {
        MinimapSyncState {
            turns: Rc::clone(&self.minimap_turns),
            active_turn_index: self.active_turn_index,
            left_gutter_px: self.minimap_left_gutter_px,
            viewport_height_px: self.minimap_viewport_height_px,
        }
    }

    fn compute_scroll_chrome(
        &self,
        raw_show_button: bool,
        scrollbar_dragging: bool,
        scroll_top_px: f32,
    ) -> (bool, bool, bool) {
        let next_scrolling = self.scrolling_to_bottom && raw_show_button && !scrollbar_dragging;
        (
            next_scrolling,
            raw_show_button && !next_scrolling,
            scroll_top_px > 2.0,
        )
    }

    pub(super) fn scroll_chrome_would_change(
        &self,
        raw_show_button: bool,
        scrollbar_dragging: bool,
        scroll_top_px: f32,
    ) -> bool {
        let (next_scrolling, next_show, next_top_fade) =
            self.compute_scroll_chrome(raw_show_button, scrollbar_dragging, scroll_top_px);
        self.scrolling_to_bottom != next_scrolling
            || self.show_scroll_to_bottom != next_show
            || self.show_top_fade != next_top_fade
    }

    pub(super) fn reconcile_scroll_chrome(
        &mut self,
        raw_show_button: bool,
        scrollbar_dragging: bool,
        scroll_top_px: f32,
    ) -> bool {
        let (next_scrolling, next_show, next_top_fade) =
            self.compute_scroll_chrome(raw_show_button, scrollbar_dragging, scroll_top_px);
        self.scrolling_to_bottom = next_scrolling;
        let changed =
            self.show_top_fade != next_top_fade || self.show_scroll_to_bottom != next_show;
        self.show_top_fade = next_top_fade;
        self.show_scroll_to_bottom = next_show;

        changed
    }
}

/// Active text selection, drag auto-scroll, and floating popup menu state.
#[derive(Default)]
pub(super) struct SelectionState {
    pub(super) range: Option<TranscriptSelection>,
    pub(super) cached_meta: RefCell<Option<CachedSelectionMeta>>,
    pub(super) extract_seq: u64,
    pub(super) dragging: bool,
    pub(super) drag_origin: Option<Point<Pixels>>,
    pub(super) drag_primary_modifier: bool,
    pub(super) menu_open: bool,
    pub(super) popup_menu: Option<TranscriptPopupMenu>,
    pub(super) popup_menu_epoch: u64,
    pub(super) registry: Rc<RefCell<SelectionRegistry>>,
    pub(super) auto_scroll_pointer: Rc<Cell<Option<Point<Pixels>>>>,
    pub(super) auto_scroll_task: Option<Task<()>>,
}

impl SelectionState {
    pub(super) fn clear_drag(&mut self) {
        self.dragging = false;
        self.drag_origin = None;
        self.drag_primary_modifier = false;
        self.auto_scroll_pointer.set(None);
        self.auto_scroll_task = None;
    }

    pub(super) fn invalidate_cache(&mut self) {
        self.extract_seq = self.extract_seq.wrapping_add(1);
        *self.cached_meta.borrow_mut() = None;
    }

    pub(super) fn set_popup(&mut self, menu: TranscriptPopupMenu) {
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

    pub(super) fn clear_range_and_context(&mut self) -> bool {
        let changed =
            self.range.take().is_some() || self.menu_open || self.clear_selection_context_menu();
        self.menu_open = false;

        if changed {
            self.invalidate_cache();
        }

        changed
    }

    pub(super) fn reset_all(&mut self) {
        self.range = None;
        self.menu_open = false;
        self.popup_menu = None;
        self.invalidate_cache();
    }
}

/// Frame pacing, off-thread Markdown parsing coordination, stream fades, and counters.
#[derive(Default)]
pub(super) struct StreamPacingState {
    pub(super) elapsed_ticker: Option<Task<()>>,
    pub(super) render_window: Option<AnyWindowHandle>,
    pub(super) window_visible: bool,
    pub(super) frame_rate_limit: FrameRateLimit,
    pub(super) display_refresh_interval: Option<Duration>,
    pub(super) deferred_rows_dirty: bool,
    pub(super) deferred_minimap_dirty: bool,
    pub(super) tail_streaming_delta_only: bool,
    pub(super) last_stream_reconcile_at: Option<Instant>,
    pub(super) deferred_flush_task: Option<Task<()>>,
    pub(super) pending_vsync_flush: bool,
    pub(super) vsync_flush_generation: u64,
    pub(super) assistant_parse_epoch: u64,
    pub(super) assistant_parse_slots: FxHashMap<TranscriptItemId, AssistantParseSlot>,
    pub(super) fade_items: HashMap<TranscriptItemId, StreamFadeItemState>,
    pub(super) fade_states: Rc<RefCell<StreamFadeStateStore<TranscriptItemId>>>,
    pub(super) reconcile_count: Cell<usize>,
    pub(super) render_count: RenderCounter,
}

impl StreamPacingState {
    pub(super) fn new() -> Self {
        Self {
            window_visible: true,
            ..Self::default()
        }
    }

    pub(super) fn has_deferred_updates(&self) -> bool {
        self.deferred_rows_dirty || self.deferred_minimap_dirty
    }

    pub(super) fn clear_deferred_flush(&mut self, clear_dirty: bool) {
        if clear_dirty {
            self.deferred_rows_dirty = false;
            self.deferred_minimap_dirty = false;
            self.tail_streaming_delta_only = false;
        }

        self.deferred_flush_task = None;
        self.pending_vsync_flush = false;
        self.vsync_flush_generation = self.vsync_flush_generation.wrapping_add(1);
    }

    pub(super) fn clear_fades(&mut self) {
        self.fade_items.clear();
        self.fade_states.borrow_mut().clear();
    }

    pub(super) fn fade_duration_ms(&self, cx: &App) -> u64 {
        if !self.window_visible || cx.reduce_motion() {
            0
        } else {
            cx.theme().motion.stream_fade_ms
        }
    }

    pub(super) fn prune_expired_fades(&mut self, now: Instant) {
        let before = self.fade_items.len();
        self.fade_items.retain(|_, state| {
            !matches!(state, StreamFadeItemState::SettlingUntil(deadline) if now >= *deadline)
        });

        if self.fade_items.len() != before {
            let active = &self.fade_items;
            self.fade_states
                .borrow_mut()
                .retain_items(|item_id| active.contains_key(item_id));
        }
    }

    pub(super) fn mark_item_streaming(
        &mut self,
        item_id: &TranscriptItemId,
        now: Instant,
        duration_ms: u64,
        upgrade_animate_initial: bool,
    ) {
        if duration_ms == 0 {
            return;
        }

        let fresh = StreamFadeItemState::Streaming {
            animate_initial: true,
            last_update_at: Some(now),
        };

        self.fade_items
            .entry(item_id.clone())
            .and_modify(|slot| match slot {
                StreamFadeItemState::Streaming {
                    animate_initial,
                    last_update_at,
                } => {
                    *animate_initial |= upgrade_animate_initial;
                    *last_update_at = Some(now);
                }
                _ => *slot = fresh,
            })
            .or_insert(fresh);
    }

    pub(super) fn mark_item_settling(
        &mut self,
        item_id: &TranscriptItemId,
        now: Instant,
        duration_ms: u64,
    ) {
        if duration_ms == 0 {
            self.fade_items.remove(item_id);
            self.fade_states.borrow_mut().remove_item(item_id);
            return;
        }

        if matches!(
            self.fade_items.get(item_id),
            Some(StreamFadeItemState::Streaming { .. })
        ) {
            let deadline = now + Duration::from_millis(duration_ms + STREAM_FADE_SETTLE_GRACE_MS);
            self.fade_items.insert(
                item_id.clone(),
                StreamFadeItemState::SettlingUntil(deadline),
            );
        }
    }

    pub(super) fn record_fade_for_stream_state(
        &mut self,
        item_id: &TranscriptItemId,
        streaming: bool,
        now: Instant,
        duration_ms: u64,
    ) {
        if streaming {
            self.mark_item_streaming(item_id, now, duration_ms, false);
        } else {
            self.mark_item_settling(item_id, now, duration_ms);
        }
    }

    pub(super) fn settle_all_fades(&mut self, now: Instant, duration_ms: u64) {
        if duration_ms == 0 {
            self.clear_fades();
            return;
        }

        let deadline = now + Duration::from_millis(duration_ms + STREAM_FADE_SETTLE_GRACE_MS);

        for state in self.fade_items.values_mut() {
            if matches!(state, StreamFadeItemState::Streaming { .. }) {
                *state = StreamFadeItemState::SettlingUntil(deadline);
            }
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
    html_loader: Option<HtmlDocumentLoader>,
    local_media_epoch: u64,
    auto_load_external_images: bool,
    focus_handle: FocusHandle,
    list_state: ListState,
    chat_width: ChatWidthPreference,
    compact_subagent_mode: bool,
    suppress_empty_hint: bool,
    pub(super) side_chat_action_enabled: bool,
    row_callbacks: ChatRowCallbacks,
    transcript: TranscriptStore,
    row_cache: RowIndexCache,
    disclosures: DisclosureStore,
    viewport: ViewportState,
    selection: SelectionState,
    find: ChatFindState,
    stream: StreamPacingState,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ChatViewEvent> for ChatView {}

impl Focusable for ChatView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Self-contained host managing a `ChatView`'s isolated flat-`PaneSlot` scrollbar overlay so
/// callers never touch `ListState`, padding constants, or raw scrollbar `EntityId` setup.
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
        self.scrollbar.update(cx, |sb, cx| sb.clear(cx));
    }

    /// Renders `chat` and its isolated scrollbar (plus an optional left minimap) as flat,
    /// non-nested `PaneSlot` islands inside a relative viewport container.
    pub fn render_stage(
        &self,
        chat: Entity<ChatView>,
        minimap: Option<Entity<MinimapView>>,
    ) -> Div {
        let mut stage = v_flex()
            .relative()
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
        Self::new_with_stream(
            TranscriptStreamKey::Main(chat_id),
            workspace_name,
            chat_width,
            cx,
        )
    }

    pub fn new_for_subagent(
        chat_id: ChatId,
        subagent_id: SubagentId,
        workspace_name: impl Into<SharedString>,
        chat_width: ChatWidthPreference,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_stream(
            TranscriptStreamKey::Subagent {
                chat_id,
                subagent_id,
            },
            workspace_name,
            chat_width,
            cx,
        )
    }

    fn new_with_stream(
        stream: TranscriptStreamKey,
        workspace_name: impl Into<SharedString>,
        chat_width: ChatWidthPreference,
        cx: &mut Context<Self>,
    ) -> Self {
        let chat_id = stream.chat_id().clone();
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
            let list_handle = list_for_handler.clone();

            // `ListState` holds a mutable `RefCell` borrow while invoking `scroll_handler`, so
            // querying pixel offsets or tail state must be deferred until the handler returns.
            cx.defer(move |cx| {
                let keep_range =
                    visible_range.start.saturating_sub(2)..visible_range.end.saturating_add(2);
                prune_owner_media_pins_outside_range(entity.entity_id(), keep_range, cx);

                let is_following_tail = list_handle.is_following_tail();
                let scroll_top_px = -f32::from(list_handle.scroll_px_offset_for_scrollbar().y);
                let scrollbar_dragging = list_handle.is_scrollbar_dragging();
                let near_top =
                    scroll_top_px <= HISTORY_PREFETCH_THRESHOLD_PX || visible_range.start <= 3;
                let raw_show_button = compute_show_scroll_to_bottom(&list_handle);

                let is_strictly_interior = |idx: usize| {
                    visible_range.contains(&idx)
                        && idx > visible_range.start
                        && idx + 1 < visible_range.end
                };

                entity.update(cx, |this, cx| {
                    if scrollbar_dragging || is_following_tail {
                        this.viewport.pinned_jump_turn = None;
                    }
                    if scrollbar_dragging {
                        this.clear_find_pending_center();
                    }

                    let mut should_notify = this.viewport.reconcile_scroll_chrome(
                        raw_show_button,
                        scrollbar_dragging,
                        scroll_top_px,
                    );

                    // Update dock flags directly when rows lie outside `visible_range` so scroll
                    // ticks across the rest of the transcript avoid re-rendering `ChatView`.
                    if let Some(plan_idx) = this.row_cache.inline_plan_row_index {
                        if visible_range.contains(&plan_idx) {
                            if is_strictly_interior(plan_idx) {
                                this.set_plan_docked(false, cx);
                            } else {
                                should_notify = true;
                            }
                        } else {
                            this.set_plan_docked(true, cx);
                        }
                    }

                    if !this.compact_subagent_mode && this.has_active_subagents() {
                        let sub_indices = &this.row_cache.active_subagent_row_indices;

                        if sub_indices.iter().any(|&idx| is_strictly_interior(idx)) {
                            this.set_subagents_docked(false, cx);
                        } else if sub_indices.iter().any(|idx| visible_range.contains(idx)) {
                            should_notify = true;
                        } else {
                            this.set_subagents_docked(true, cx);
                        }
                    }

                    if near_top
                        && this.has_more_history()
                        && this.viewport.loading_older_history_epoch.is_none()
                    {
                        let request_epoch = this.transcript.window.epoch();
                        this.viewport.loading_older_history_epoch = Some(request_epoch);
                        should_notify = true;

                        cx.emit(ChatViewEvent::LoadOlderHistory {
                            chat_id: this.chat_id.clone(),
                            before_index: this.transcript.window.first_seq(),
                            request_epoch,
                        });
                    }

                    if should_notify {
                        cx.notify();
                    }
                });
            });
        });

        let theme_typography = |t: &Theme| {
            (
                t.typography.body_font_size.to_bits(),
                t.typography.body_line_height.to_bits(),
                t.prose_font_family.clone(),
            )
        };
        let mut last_typography = theme_typography(cx.theme());

        let theme_sub = cx.observe_global::<Theme>(move |this, cx| {
            let next = theme_typography(cx.theme());

            if last_typography != next {
                last_typography = next;
                this.list_state.remeasure();
            }

            sync_html_webview_theme(cx);
            cx.notify();
        });

        let diff_theme_sub = cx.observe_global::<DiffThemeColors>(|_this, cx| cx.notify());
        let owner_id = cx.entity_id();

        let release_sub = cx.on_release(move |_this, cx| {
            release_owner_html_previews(owner_id, cx);
            release_owner_media_pins(owner_id, cx);
            flush_pending_image_gpu_drops(cx);
            flush_pending_mermaid_gpu_drops(cx);
            flush_pending_math_gpu_drops(cx);
        });

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            this.sync_find_input_locale(cx);
            cx.notify();
        });

        Self {
            chat_id,
            workspace_name: workspace_name.into(),
            workspace_root: None,
            image_loader: None,
            html_loader: None,
            local_media_epoch: 1,
            auto_load_external_images: false,
            focus_handle: cx.focus_handle(),
            list_state,
            chat_width,
            compact_subagent_mode: false,
            suppress_empty_hint: false,
            side_chat_action_enabled: false,
            row_callbacks: ChatRowCallbacks::new(cx.weak_entity()),
            transcript: TranscriptStore::new(stream),
            row_cache: RowIndexCache::default(),
            disclosures: DisclosureStore::default(),
            viewport: ViewportState::new(),
            selection: SelectionState::default(),
            find: ChatFindState::new(),
            stream: StreamPacingState::new(),
            _subscriptions: vec![theme_sub, diff_theme_sub, release_sub, locale_sub],
        }
    }

    pub fn chat_id(&self) -> &ChatId {
        &self.chat_id
    }

    pub fn stream(&self) -> &TranscriptStreamKey {
        self.transcript.window.stream()
    }

    pub fn window_epoch(&self) -> u64 {
        self.transcript.window.epoch()
    }

    pub fn is_loading_older_history(&self) -> bool {
        self.viewport.is_loading_older_history()
    }

    /// Binds this pane to a subagent stream key so cross-subagent pages are rejected.
    pub fn set_subagent_stream(&mut self, subagent_id: SubagentId, cx: &mut Context<Self>) {
        let changed = match self.transcript.window.stream().subagent_id().cloned() {
            Some(prev) => self.transcript.window.rebind_subagent(&prev, subagent_id),
            None => {
                *self.transcript.window.stream_mut() = TranscriptStreamKey::Subagent {
                    chat_id: self.chat_id.clone(),
                    subagent_id,
                };
                true
            }
        };

        if changed && self.viewport.loading_older_history_epoch.take().is_some() {
            cx.notify();
        }
    }

    /// Estimates UI-side heap memory held by this `ChatView` on demand for memory diagnostics.
    pub fn estimate_memory_bytes(&self) -> usize {
        let (t, v, r) = (&self.transcript, &self.viewport, &self.row_cache);
        let items = t.window.items();

        size_of::<Self>()
            + size_of_val(items)
            + items
                .iter()
                .map(TranscriptItem::estimated_bytes)
                .sum::<usize>()
            + t.pending_user_messages
                .iter()
                .map(|m| size_of::<UserMessageItem>() + m.text.capacity())
                .sum::<usize>()
            + self
                .disclosures
                .bg_task_outputs
                .values()
                .map(Self::bg_task_output_entry_bytes)
                .sum::<usize>()
            + v.outline_entries.capacity() * size_of::<OutlineEntry>()
            + v.outline_entries
                .iter()
                .map(|e| e.user_preview.len() + e.assistant_preview.as_ref().map_or(0, String::len))
                .sum::<usize>()
            + v.minimap_turns.len() * size_of::<MinimapTurn>()
            + v.minimap_turns
                .iter()
                .map(|m| m.user_preview.len() + m.assistant_preview.as_deref().map_or(0, str::len))
                .sum::<usize>()
            + r.row_index_by_key.capacity() * (size_of::<(SharedString, usize)>() + 1)
            + r.row_index_by_key.keys().map(|k| k.len()).sum::<usize>()
            + self.stream.fade_items.capacity()
                * (size_of::<(TranscriptItemId, StreamFadeItemState)>() + 1)
            + t.grouper.estimated_bytes()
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
        self.viewport.external_scrollbar_view = view_id;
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
        self.stream.render_window = window;
    }

    pub fn is_window_visible(&self) -> bool {
        self.stream.window_visible
    }

    pub fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.stream.window_visible == visible {
            return;
        }

        self.stream.window_visible = visible;

        if !visible {
            self.stream.clear_deferred_flush(false);
            self.stream.elapsed_ticker = None;
            self.stream.clear_fades();
            release_owner_media_pins(cx.entity_id(), cx);
            return;
        }

        self.sync_elapsed_ticker(cx);
        self.reload_open_background_task_outputs(None, cx);

        if self.stream.has_deferred_updates() {
            self.flush_deferred_stream_updates(cx);
        } else if has_cached_media_bitmaps() {
            cx.notify();
        }
    }

    pub fn set_frame_rate_limit(&mut self, limit: FrameRateLimit, cx: &mut Context<Self>) {
        if self.stream.frame_rate_limit == limit {
            return;
        }

        self.stream.frame_rate_limit = limit;

        if self.stream.window_visible && self.stream.has_deferred_updates() {
            self.stream.deferred_flush_task = None;
            self.flush_deferred_stream_updates(cx);
        }
    }

    pub fn set_display_refresh_interval(&mut self, interval: Option<Duration>) {
        self.stream.display_refresh_interval = interval;
    }

    pub fn reconcile_count(&self) -> usize {
        self.stream.reconcile_count.get()
    }

    pub fn has_deferred_updates(&self) -> bool {
        self.stream.has_deferred_updates()
    }

    pub fn is_elapsed_ticker_active(&self) -> bool {
        self.stream.elapsed_ticker.is_some()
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

    pub(super) fn dismiss_popup_menu_if_epoch(&mut self, epoch: u64, cx: &mut Context<Self>) {
        if self.selection.popup_menu_epoch == epoch && self.selection.popup_menu.take().is_some() {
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
        self.selection.menu_open = false;
        window.focus(&self.focus_handle, cx);

        self.selection
            .set_popup(TranscriptPopupMenu::ImageContext(ImageContextMenuState {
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
            move || load_raw_image_bytes(&source, loader.as_ref()).map(|res| res.bytes),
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
        self.transcript.window.cursor()
    }

    pub fn slots(&self) -> &ViewSlots {
        self.transcript.window.slots()
    }

    pub fn items(&self) -> &[TranscriptItem] {
        self.transcript.window.items()
    }

    pub fn registered_min_fade_alpha(&self, row_key_prefix: &str) -> Option<f32> {
        self.selection
            .registry
            .borrow()
            .segments()
            .iter()
            .filter(|seg| seg.id.row_key.as_ref().starts_with(row_key_prefix))
            .filter_map(|seg| seg.min_fade_alpha)
            .reduce(f32::min)
    }

    pub fn row_count(&self) -> usize {
        self.transcript.grouper.len()
    }

    pub fn rows(&self) -> &[Rc<PreparedRow>] {
        self.transcript.grouper.rows()
    }

    /// Returns a compact plain-text preview of the latest assistant reply for Task Feed cards.
    pub fn latest_assistant_preview(&self) -> Option<String> {
        for row in self.transcript.grouper.rows().iter().rev() {
            if let PreparedRow::AssistantMarkdown(assistant) = row.as_ref()
                && let Some(preview) = assistant.preview_text.as_deref()
            {
                let compact = truncate_chars_plain(preview, 200);
                if !compact.is_empty() {
                    return Some(compact);
                }
            }
        }

        for item in self.transcript.window.items().iter().rev() {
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
        if let Some(cached) = self.row_cache.changed_file_count.get() {
            return cached;
        }

        let mut paths = HashSet::new();

        for item in self.transcript.window.items() {
            if let TranscriptItem::ToolCall(tool) = item
                && let Some(diffs) = &tool.diffs
            {
                for diff in diffs {
                    paths.insert(diff.path.as_str());
                }
            }
        }

        let count = paths.len();
        self.row_cache.changed_file_count.set(Some(count));

        count
    }

    pub fn has_more_history(&self) -> bool {
        self.transcript.has_more_history()
    }

    pub fn latest_activity_at_ms(&self) -> Option<u64> {
        self.transcript.latest_activity_at_ms
    }

    pub fn show_scroll_to_bottom(&self) -> bool {
        self.viewport.show_scroll_to_bottom
    }

    pub fn inline_plan_row_index(&self) -> Option<usize> {
        self.row_cache.inline_plan_row_index
    }

    pub fn is_plan_docked(&self) -> bool {
        self.viewport.plan_docked
    }

    pub fn is_subagents_docked(&self) -> bool {
        self.viewport.subagents_docked
    }

    pub fn scroll_to_top(&mut self, cx: &mut Context<Self>) {
        self.viewport.pinned_jump_turn = None;
        self.viewport.scrolling_to_bottom = false;
        self.list_state.scroll_to(ListOffset {
            item_ix: 0,
            offset_in_item: px(0.0),
        });
        cx.notify();
    }

    pub fn minimap_sync_state(&self) -> MinimapSyncState {
        self.viewport.minimap_sync_state()
    }

    pub fn set_outline_entries(&mut self, entries: Vec<OutlineEntry>, cx: &mut Context<Self>) {
        if self.viewport.outline_entries == entries {
            return;
        }
        self.viewport.outline_entries = entries;
        self.rebuild_minimap_turns(cx);
    }

    pub fn jump_to_turn_row(
        &mut self,
        turn_index: usize,
        row_index: usize,
        cx: &mut Context<Self>,
    ) {
        let clamped_turn = turn_index.min(self.viewport.minimap_turns.len().saturating_sub(1));
        self.viewport.pinned_jump_turn = Some(clamped_turn);
        self.viewport.scrolling_to_bottom = false;

        if self.viewport.active_turn_index != Some(clamped_turn) {
            self.viewport.active_turn_index = Some(clamped_turn);
            self.emit_minimap_state(cx);
        }

        self.list_state.scroll_to_smooth(ListOffset {
            item_ix: row_index,
            offset_in_item: px(0.0),
        });
        cx.notify();
    }

    pub fn jump_to_item_id(&mut self, item_id: &TranscriptItemId, cx: &mut Context<Self>) -> bool {
        let Some((turn_index, row_index)) = self
            .viewport
            .minimap_turns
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
        let rows = self.transcript.grouper.rows();

        let direct_row_index = rows.iter().position(|row| match row.as_ref() {
            PreparedRow::UserMessage(r) => &r.item_id == item_id,
            PreparedRow::AssistantMarkdown(r) => &r.item_id == item_id,
            PreparedRow::Artifact(r) => &r.item_id == item_id,
            PreparedRow::Notice(r) => r.key.as_ref().strip_prefix("notice-") == Some(target_id_str),
            PreparedRow::QuestionAnswer(r) => {
                r.key.as_ref().strip_prefix("qa-") == Some(target_id_str)
            }
            PreparedRow::SubagentGroup(r) => r.entries.iter().any(|e| &e.item_id == item_id),
            PreparedRow::BackgroundTaskGroup(r) => r.entries.iter().any(|e| &e.item_id == item_id),
            PreparedRow::WorkGroup(r) => r.semantic_groups.iter().any(|g| {
                g.steps
                    .iter()
                    .any(|s| matches!(s, WorkStep::Thought { item_id: id, .. } if id == item_id))
            }),
            _ => false,
        });

        let resolved_row_index = direct_row_index.or_else(|| {
            let loaded_item = self
                .transcript
                .window
                .items()
                .iter()
                .find(|item| item.id() == item_id)?;
            let target_turn = hint_turn.unwrap_or_else(|| loaded_item.turn());

            // Prefer the WorkGroup row for tool/thought/plan hits in that turn, then any row in that turn.
            rows.iter()
                .position(|row| matches!(row.as_ref(), PreparedRow::WorkGroup(r) if r.turn == target_turn))
                .or_else(|| rows.iter().position(|row| row_turn(row.as_ref()) == Some(target_turn)))
        });

        let Some(row_index) = resolved_row_index else {
            return false;
        };

        self.viewport.pinned_jump_turn = None;
        self.viewport.scrolling_to_bottom = false;
        self.list_state.scroll_to_smooth(ListOffset {
            item_ix: row_index,
            offset_in_item: px(0.0),
        });
        cx.notify();

        true
    }

    pub fn scroll_by_wheel(&mut self, delta: ScrollDelta, cx: &mut Context<Self>) {
        self.viewport.pinned_jump_turn = None;
        self.viewport.scrolling_to_bottom = false;
        let pixel_delta = delta.pixel_delta(px(20.0));
        self.list_state.scroll_by(-pixel_delta.y);
        cx.notify();
    }

    pub fn reset_render_count(&self) {
        self.stream.render_count.reset();
    }

    pub fn set_workspace_root(&mut self, root: Option<SharedString>) {
        self.workspace_root = root;
    }

    pub fn set_fork_info(&mut self, fork_info: Option<ForkBannerInfo>, cx: &mut Context<Self>) {
        if self.transcript.fork_info == fork_info {
            return;
        }

        self.transcript.fork_info = fork_info;
        let update = self.reconcile_rows_and_schedule(false, cx);
        self.apply_list_update(update, false);
        self.rebuild_minimap_turns(cx);
        cx.notify();
    }
}

impl ChatView {
    fn render_empty_transcript(&self, entity: Entity<Self>, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let selector_chat_id = self.chat_id.clone();

        let mut empty = v_flex()
            .id("chat-view-empty")
            .debug_selector(move || format!("chat-view:{}", selector_chat_id.as_str()))
            .relative()
            .size_full()
            .px(px(24.0))
            .on_mouse_down(MouseButton::Left, |_, window, _| {
                window.prevent_default();
            })
            .on_click(cx.listener(|_this, _event: &ClickEvent, _window, cx| {
                cx.emit(ChatViewEvent::FocusComposer);
            }));

        if let Some(fork_info) = &self.transcript.fork_info {
            let mut banner_col = div().w_full().mx_auto().pt(px(12.0));
            if let Some(max_w) = chat_max_width_px(self.chat_width) {
                banner_col = banner_col.max_w(px(max_w));
            }
            empty = empty.child(banner_col.child(render_fork_banner(fork_info, entity, cx)));
        }

        if !self.suppress_empty_hint {
            empty = empty.child(div().flex_1().flex().items_center().justify_center().child(
                text_el(
                    13.5,
                    theme.fg_muted,
                    tr!(
                        cx,
                        "chat.empty_prompt_hint",
                        workspace = self.workspace_name.as_ref()
                    ),
                ),
            ));
        }

        if let Some(find_bar) = self.render_find_bar_overlay(cx) {
            empty = empty.child(find_bar);
        }

        empty.into_any_element()
    }

    fn build_viewport_probe_canvas(
        &self,
        has_plan_card: bool,
        track_subagents: bool,
        track_minimap: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let read_probe = Rc::clone(&self.viewport.frame_probe);
        let read_find_rect = Rc::clone(&self.find.active_rect);
        let find_pending_center = self.find.center_state.is_some();
        let list_handle = self.list_state.clone();
        let weak_probe = cx.weak_entity();

        canvas(
            move |viewport_bounds, _window, cx| {
                if find_pending_center && let Some(match_rect) = read_find_rect.get() {
                    defer_weak_update(&weak_probe, cx, move |this, cx| {
                        this.complete_find_center(match_rect, viewport_bounds, cx);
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
                let raw_show_button = compute_show_scroll_to_bottom(&list_handle);
                let scrollbar_dragging = list_handle.is_scrollbar_dragging();
                let scroll_top_px = -f32::from(list_handle.scroll_px_offset_for_scrollbar().y);

                if entity.read(cx).viewport.scroll_chrome_would_change(
                    raw_show_button,
                    scrollbar_dragging,
                    scroll_top_px,
                ) {
                    defer_weak_update(&weak_probe, cx, move |this, cx| {
                        if this.viewport.reconcile_scroll_chrome(
                            raw_show_button,
                            scrollbar_dragging,
                            scroll_top_px,
                        ) {
                            cx.notify();
                        }
                    });
                }

                let probe = read_probe.borrow();

                if has_plan_card {
                    let next_docked = !probe
                        .plan_card_bounds
                        .is_some_and(|b| bounds_intersects_viewport(b, viewport_bounds));

                    if entity.read(cx).is_plan_docked() != next_docked {
                        defer_weak_update(&weak_probe, cx, move |this, cx| {
                            this.set_plan_docked(next_docked, cx);
                        });
                    }
                }

                if track_subagents {
                    let next_docked = !probe
                        .active_subagent_bounds
                        .iter()
                        .any(|&b| bounds_intersects_viewport(b, viewport_bounds));

                    if entity.read(cx).is_subagents_docked() != next_docked {
                        defer_weak_update(&weak_probe, cx, move |this, cx| {
                            this.set_subagents_docked(next_docked, cx);
                        });
                    }
                }

                if track_minimap {
                    let view = entity.read(cx);
                    let viewport_w = f32::from(viewport_bounds.size.width);
                    let viewport_h = f32::from(viewport_bounds.size.height);

                    let content_w = match chat_max_width_px(view.chat_width) {
                        Some(max_w) => (viewport_w - 48.0).clamp(0.0, max_w),
                        None => (viewport_w - 48.0).max(0.0),
                    };

                    let left_gutter_px = ((viewport_w - content_w) * 0.5).max(0.0);

                    let next_active = resolve_active_turn_index(&ActiveTurnQuery {
                        turns: &view.viewport.minimap_turns,
                        prepainted_rows: &probe.row_bounds,
                        viewport_top: f32::from(viewport_bounds.top()),
                        viewport_bottom: f32::from(viewport_bounds.bottom()),
                        scroll_top_px,
                        max_scroll_px: f32::from(list_handle.max_offset_for_scrollbar().y),
                        is_following_tail: list_handle.is_following_tail(),
                        has_more_history: view.has_more_history(),
                        pinned_jump_turn: view.viewport.pinned_jump_turn,
                    });

                    if view.viewport.active_turn_index != next_active
                        || (view.viewport.minimap_left_gutter_px - left_gutter_px).abs() >= 1.0
                        || (view.viewport.minimap_viewport_height_px - viewport_h).abs() >= 1.0
                    {
                        defer_weak_update(&weak_probe, cx, move |this, cx| {
                            this.apply_minimap_probe(next_active, left_gutter_px, viewport_h, cx);
                        });
                    }
                }
            },
            |_bounds, _state, _window, _cx| {},
        )
        .absolute()
        .inset_0()
        .into_any_element()
    }

    fn render_scrollbar_layer(&self) -> AnyElement {
        if let Some(sb_view) = self.viewport.external_scrollbar_view {
            let list_for_sb = self.list_state.clone();
            let last_sb = Rc::clone(&self.viewport.last_scrollbar_sync);

            canvas(
                move |_bounds, _window, cx| {
                    let sample = (
                        f32::from(list_for_sb.scroll_px_offset_for_scrollbar().y).to_bits(),
                        f32::from(list_for_sb.max_offset_for_scrollbar().y).to_bits(),
                    );

                    if last_sb.get() != sample {
                        last_sb.set(sample);
                        cx.defer(move |cx| cx.notify(sb_view));
                    }
                },
                |_bounds, _state, _window, _cx| {},
            )
            .absolute()
            .size(px(0.0))
            .into_any_element()
        } else {
            Scrollbar::for_list(self.list_state.clone())
                .list_vertical_padding(px(LIST_VERTICAL_PADDING_PX))
                .auto_hide(Scrollbar::DEFAULT_AUTO_HIDE_DELAY)
                .into_any_element()
        }
    }

    fn render_popup_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let epoch = self.selection.popup_menu_epoch;
        let entity = cx.entity();

        let selection_menu_data = || {
            let sel = self
                .selection
                .range
                .as_ref()
                .filter(|s| !s.is_collapsed())?;
            let (has_text, detected, in_shell_block) = self.resolve_selection_meta(sel);

            has_text.then(|| {
                (
                    sel,
                    self.build_selection_menu_payload(detected, in_shell_block, cx),
                )
            })
        };

        match &self.selection.popup_menu {
            Some(TranscriptPopupMenu::SelectionContext(menu_pos)) => {
                let (_, (detected, callbacks)) = selection_menu_data()?;

                Some(render_selection_context_menu(
                    *menu_pos,
                    epoch,
                    detected.as_ref(),
                    callbacks,
                    menu_dismiss_epoch(&entity, epoch),
                    cx,
                ))
            }
            Some(TranscriptPopupMenu::Link(link_state)) => {
                Some(self.render_link_popup_overlay(link_state, epoch, cx))
            }
            Some(TranscriptPopupMenu::ImageContext(img_state)) => {
                self.render_image_context_popup_overlay(img_state, epoch, cx)
            }
            None if self.selection.menu_open => {
                let (selection, (detected, callbacks)) = selection_menu_data()?;

                let anchor_bounds = self
                    .selection
                    .registry
                    .borrow()
                    .selection_anchor_bounds(selection)?;

                let viewport_bounds = self.viewport.frame_probe.borrow().viewport_bounds;

                Some(render_selection_menu(
                    anchor_bounds,
                    viewport_bounds,
                    detected.as_ref(),
                    callbacks,
                    cx,
                ))
            }
            None => None,
        }
    }

    fn render_link_popup_overlay(
        &self,
        link_state: &LinkMenuState,
        expected_popup_epoch: u64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let entity = cx.entity();
        let open_target = link_state.target.clone();

        let primary_copy_text = match &link_state.target {
            DetectedTarget::LocalFile { file_path, .. } => {
                self.resolve_full_path(file_path.as_ref())
            }
            DetectedTarget::ExternalUrl { url, .. } => url.clone(),
        };

        let (on_preview_image, on_reveal, on_add_reference) = match &link_state.target {
            DetectedTarget::LocalFile { raw, file_path, .. } => {
                let root = self.workspace_root.as_deref();

                let preview = resolve_local_image_gallery_item(raw.as_ref(), root, None)
                    .or_else(|| resolve_local_image_gallery_item(file_path.as_ref(), root, None))
                    .map(|item| {
                        menu_dismiss_emit(
                            &entity,
                            ImageLightboxRequest {
                                images: vec![item],
                                initial_index: 0,
                            },
                            ChatViewEvent::OpenImageLightbox,
                        )
                    });

                (
                    preview,
                    Some(menu_dismiss_emit(
                        &entity,
                        file_path.clone(),
                        ChatViewEvent::RevealFile,
                    )),
                    Some(menu_dismiss_emit(
                        &entity,
                        file_path.clone(),
                        ChatViewEvent::AddFileReference,
                    )),
                )
            }
            DetectedTarget::ExternalUrl { .. } => (None, None, None),
        };

        let callbacks = LinkMenuCallbacks {
            on_open_default: menu_dismiss_action(&entity, move |this, cx| {
                this.open_detected_target(&open_target, cx);
            }),
            on_preview_image,
            on_reveal,
            on_add_reference,
            on_copy_primary: menu_dismiss_emit(&entity, primary_copy_text, ChatViewEvent::CopyText),
            on_copy_relative: link_state
                .relative_path
                .as_ref()
                .map(|rel| menu_dismiss_emit(&entity, rel.clone(), ChatViewEvent::CopyText)),
            on_dismiss: menu_dismiss_epoch(&entity, expected_popup_epoch),
        };

        render_link_menu(
            link_state,
            self.viewport.frame_probe.borrow().viewport_bounds,
            callbacks,
            cx,
        )
    }

    fn render_image_context_popup_overlay(
        &self,
        img_state: &ImageContextMenuState,
        expected_popup_epoch: u64,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let active_item = img_state
            .gallery
            .images
            .get(img_state.gallery.initial_index)?;
        let entity = cx.entity();
        let emit_str = |s: SharedString, ev: fn(SharedString) -> ChatViewEvent| {
            menu_dismiss_emit(&entity, s, ev)
        };

        let (on_copy_path, on_copy_relative_path, on_open_file, on_reveal_file) =
            match &active_item.source {
                ImageSourceRef::LocalFile { path } => (
                    Some(emit_str(
                        self.resolve_full_path(path.as_ref()),
                        ChatViewEvent::CopyText,
                    )),
                    img_state
                        .relative_path
                        .as_ref()
                        .map(|rel| emit_str(rel.clone(), ChatViewEvent::CopyText)),
                    Some(emit_str(path.clone(), ChatViewEvent::OpenFile)),
                    Some(emit_str(path.clone(), ChatViewEvent::RevealFile)),
                ),
                _ => (None, None, None, None),
            };

        let (on_copy_url, on_open_url) = match &active_item.source {
            ImageSourceRef::RemoteUrl { url } => (
                Some(emit_str(url.clone(), ChatViewEvent::CopyText)),
                Some(emit_str(url.clone(), ChatViewEvent::OpenUrl)),
            ),
            _ => (None, None),
        };

        let source_for_copy = active_item.source.clone();
        let item_for_save = active_item.clone();

        let callbacks = ImageContextMenuCallbacks {
            on_view_lightbox: menu_dismiss_emit(
                &entity,
                img_state.gallery.clone(),
                ChatViewEvent::OpenImageLightbox,
            ),
            on_copy_image: menu_dismiss_action(&entity, move |this, cx| {
                this.copy_image_from_context_menu(source_for_copy.clone(), cx);
            }),
            on_save_image: menu_dismiss_action(&entity, move |this, cx| {
                this.save_image_from_context_menu(item_for_save.clone(), cx);
            }),
            on_copy_path,
            on_copy_relative_path,
            on_open_file,
            on_reveal_file,
            on_copy_url,
            on_open_url,
            on_dismiss: menu_dismiss_epoch(&entity, expected_popup_epoch),
        };

        Some(render_image_context_menu(
            img_state.position,
            expected_popup_epoch,
            callbacks,
            cx,
        ))
    }
}

impl Render for ChatView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.stream.render_count.record();

        if !self.stream.fade_items.is_empty() {
            self.stream
                .prune_expired_fades(cx.background_executor().now());
        }

        if self.stream.pending_vsync_flush
            && self.stream.window_visible
            && self.stream.has_deferred_updates()
        {
            self.flush_deferred_stream_updates_impl(true, cx);
        }

        self.schedule_find_index_if_stale(false, cx);
        let has_plan_card = self.inline_plan_row_index().is_some();
        let track_subagents = !self.compact_subagent_mode && self.has_active_subagents();

        if (!has_plan_card && self.viewport.plan_docked)
            || (!track_subagents && self.viewport.subagents_docked)
        {
            defer_weak_update(&cx.weak_entity(), cx, move |this, cx| {
                if !has_plan_card {
                    this.set_plan_docked(false, cx);
                }
                if !track_subagents {
                    this.set_subagents_docked(false, cx);
                }
            });
        }

        let entity = cx.entity();

        if self.transcript.grouper.is_empty() && !self.viewport.is_loading_older_history() {
            return self.render_empty_transcript(entity, cx);
        }

        let theme = cx.theme();
        let list_entity = entity.clone();
        let frame_now_ms = now_ms();

        let transcript_list = list(self.list_state.clone(), move |ix, _window, cx| {
            let owner = list_entity.entity_id();
            let mut pending = PendingAssetQueues::default();

            let element = with_media_pin_row(owner, ix, cx, |cx| {
                list_entity.read(cx).render_row(
                    ix,
                    frame_now_ms,
                    list_entity.clone(),
                    &mut pending,
                    cx,
                )
            });

            if !pending.is_empty() {
                let loader = (!pending.images.is_empty())
                    .then(|| list_entity.read(cx).image_loader.clone())
                    .flatten();
                pending.dispatch_now(loader, list_entity.downgrade(), cx);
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
                cx.listener(|this, e: &MouseDownEvent, w, cx| this.handle_mouse_down(e, w, cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, e: &MouseDownEvent, w, cx| {
                    this.handle_right_mouse_down(e, w, cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, w, cx| {
                this.handle_mouse_move(e, w, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, e: &MouseUpEvent, w, cx| this.handle_mouse_up(e, w, cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, e: &MouseUpEvent, w, cx| this.handle_mouse_up_out(e, w, cx)),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                if this.handle_find_shortcut_key(event, cx) {
                    cx.stop_propagation();
                    return;
                }
                this.handle_key_down(event, cx);
            }))
            .on_scroll(cx.listener(|this, _event: &ScrollEvent, _window, cx| {
                this.viewport.scrolling_to_bottom = false;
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

        let track_minimap = self.viewport.minimap_turns.len() >= MINIMAP_MIN_TURNS;

        let reset_probe = Rc::clone(&self.viewport.frame_probe);
        let reset_selection = Rc::clone(&self.selection.registry);
        let reset_find_rect = Rc::clone(&self.find.active_rect);

        container = container
            .child(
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
            )
            .child(transcript_list)
            .child(self.build_viewport_probe_canvas(
                has_plan_card,
                track_subagents,
                track_minimap,
                cx,
            ));

        if !self.transcript.grouper.is_empty() {
            if self.viewport.show_top_fade {
                container = container.child(EdgeFadeMask::top(theme.bg_canvas, px(28.0)));
            }
            container = container.child(EdgeFadeMask::bottom(theme.bg_canvas, px(36.0)));
        }

        container = container.child(self.render_scrollbar_layer());

        if self.viewport.is_loading_older_history() {
            container = container.child(
                div()
                    .absolute()
                    .top(px(10.0))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(
                        h_stack(6.0)
                            .pad_xy(10.0, 4.0)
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

        if self.viewport.show_scroll_to_bottom {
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

        if let Some(popup) = self.render_popup_overlay(cx) {
            container = container.child(popup);
        }

        container.into_any_element()
    }
}

pub(super) fn bounds_intersects_viewport(bounds: Bounds<Pixels>, viewport: Bounds<Pixels>) -> bool {
    bounds.bottom() > viewport.top() && bounds.top() < viewport.bottom()
}

pub(super) fn menu_dismiss_action(
    entity: &Entity<ChatView>,
    f: impl Fn(&mut ChatView, &mut Context<ChatView>) + 'static,
) -> SelectionMenuAction {
    let entity = entity.clone();

    Rc::new(move |_window, cx| {
        entity.update(cx, |this, cx| {
            this.dismiss_floating_menus(cx);
            f(this, cx);
        });
    })
}

pub(super) fn menu_dismiss_emit<T: Clone + 'static>(
    entity: &Entity<ChatView>,
    value: T,
    make_event: fn(T) -> ChatViewEvent,
) -> SelectionMenuAction {
    menu_dismiss_action(entity, move |_this, cx| cx.emit(make_event(value.clone())))
}

fn menu_dismiss_epoch(entity: &Entity<ChatView>, epoch: u64) -> SelectionMenuAction {
    let entity = entity.clone();
    Rc::new(move |_window, cx| {
        entity.update(cx, |this, cx| {
            this.dismiss_popup_menu_if_epoch(epoch, cx);
        });
    })
}

pub(super) fn defer_weak_update(
    weak: &WeakEntity<ChatView>,
    cx: &mut App,
    f: impl FnOnce(&mut ChatView, &mut Context<ChatView>) + 'static,
) {
    let weak = weak.clone();
    cx.defer(move |cx| {
        let _ = weak.update(cx, f);
    });
}

fn row_turn(row: &PreparedRow) -> Option<u32> {
    match row {
        PreparedRow::AssistantMarkdown(r) => Some(r.turn),
        PreparedRow::UserMessage(r) => Some(r.turn),
        PreparedRow::Notice(r) => Some(r.turn),
        PreparedRow::QuestionAnswer(r) => Some(r.turn),
        PreparedRow::Artifact(r) => Some(r.turn),
        PreparedRow::SubagentGroup(r) => Some(r.turn),
        PreparedRow::BackgroundTaskGroup(r) => Some(r.turn),
        _ => None,
    }
}

fn compute_show_scroll_to_bottom(list_handle: &ListState) -> bool {
    should_show_scroll_to_bottom_with_padding(
        list_handle,
        LIST_VERTICAL_PADDING_PX,
        SCROLL_TO_BOTTOM_THRESHOLD_PX,
    )
}

pub(super) fn chat_max_width_px(chat_width: ChatWidthPreference) -> Option<f32> {
    chat_width.max_width_px().map(|w| w as f32)
}
