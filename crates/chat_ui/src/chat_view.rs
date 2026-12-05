//! Virtualized conversation transcript pane backed by a single GPUI `ListState`.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, Entity, EventEmitter, FollowMode, FontWeight,
    InteractiveElement, IntoElement, ListAlignment, ListOffset, ListState, ParentElement, Pixels,
    Render, ScrollDelta, ScrollEvent, SharedString, StatefulInteractiveElement, Styled,
    Subscription, Task, Window, canvas, div, list, px,
};
use nmt_protocol::chat::{
    BackgroundTaskStatus, BlobRef, ChatPatch, ChatPhase, ChatSnapshot, ChatTurnMetrics,
    FileReference, NoticeLevel, OutlineEntry, QuestionAnswerOutcome, SubagentStatus,
    TranscriptItem, UserMessageItem, ViewCursor, ViewOp, ViewSlotPatch, ViewSlots,
};
use nmt_protocol::id::{ChatId, TranscriptItemId};
use nmt_protocol::state::{CHAT_WIDTH_COMFORTABLE_PX, CHAT_WIDTH_WIDE_PX, ChatWidthPreference};
use nmt_ui::{
    ActiveTheme, AnimatedDisclosureSet, Icon, IconName, Scrollbar, ShimmerText, Spinner, Theme,
    UiLocale, tr,
};

use crate::diff_summary::{TurnFooterRenderContext, render_turn_footer};
use crate::grouper::{
    BackgroundTaskGroupRow, GrouperUpdate, NoticeRow, PendingStatusInput, PreparedRow,
    QuestionAnswerRow, SubagentGroupRow, TranscriptGrouper, TurnInterruptedRow,
    format_elapsed_duration,
};
use crate::highlight::{HighlightRequest, dispatch_highlight_requests};
use crate::markdown::{MarkdownRenderContext, render_markdown_blocks};
use crate::minimap::{
    ActiveTurnQuery, MINIMAP_MIN_TURNS, MinimapSyncState, MinimapTurn, derive_loaded_minimap_turns,
    merge_outline_with_loaded_turns, resolve_active_turn_index,
};
use crate::plan_card::render_plan_card;
use crate::user_bubble::render_user_bubble;
use crate::work_group::{WorkGroupRenderContext, render_work_group};

pub const HISTORY_PREFETCH_THRESHOLD_PX: f32 = 800.0;
const LIST_OVERDRAW_PX: f32 = 400.0;

#[derive(Clone, Debug)]
pub enum ChatViewEvent {
    CopyText(SharedString),
    OpenFile(SharedString),
    RevealFile(SharedString),
    ForkTurn {
        chat_id: ChatId,
        turn: u32,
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
    MinimapChanged {
        chat_id: ChatId,
        state: MinimapSyncState,
    },
}

#[derive(Default)]
struct TurnMetricsTracker {
    turn: u32,
    turn_started_at_ms: Option<u64>,
    first_token_at_ms: Option<u64>,
    streamed_chars: usize,
    latest: Option<ChatTurnMetrics>,
}

impl TurnMetricsTracker {
    fn on_turn_start(&mut self, turn: u32, started_at_ms: u64) {
        self.turn = turn;
        self.turn_started_at_ms = Some(started_at_ms);
        self.first_token_at_ms = None;
        self.streamed_chars = 0;
    }

    fn on_stream_delta(&mut self, delta_len: usize, now_ms: u64) {
        if self.turn_started_at_ms.is_none() {
            return;
        }

        if self.first_token_at_ms.is_none() && delta_len > 0 {
            self.first_token_at_ms = Some(now_ms);
        }

        self.streamed_chars = self.streamed_chars.saturating_add(delta_len);
    }

    fn finish_turn(&mut self, ended_at_ms: u64) -> Option<ChatTurnMetrics> {
        let started_at_ms = self.turn_started_at_ms.take()?;

        let ttft_ms = self
            .first_token_at_ms
            .map(|first| first.saturating_sub(started_at_ms));

        let generation_ms = self
            .first_token_at_ms
            .map(|first| ended_at_ms.saturating_sub(first))
            .filter(|ms| *ms > 0);

        let estimated_tokens = (self.streamed_chars as f64 / 4.0).round() as u64;

        let tokens_per_sec = match (generation_ms, estimated_tokens) {
            (Some(ms), tokens) if tokens > 0 => Some((tokens as f64) / (ms as f64 / 1000.0)),
            _ => None,
        };

        let metrics = ChatTurnMetrics {
            turn: self.turn,
            ttft_ms,
            api_ttft_ms: None,
            cache_hit_rate: None,
            cached_read_tokens: None,
            cache_write_tokens: None,
            total_input_tokens: None,
            output_tokens: (estimated_tokens > 0).then_some(estimated_tokens),
            generation_ms,
            tokens_per_sec,
            tokens_per_sec_estimated: true,
            streaming: false,
            updated_at_ms: ended_at_ms,
        };

        self.first_token_at_ms = None;
        self.streamed_chars = 0;
        self.latest = Some(metrics.clone());

        Some(metrics)
    }

    fn latest(&self) -> Option<&ChatTurnMetrics> {
        self.latest.as_ref()
    }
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

/// Virtualized transcript view hosting one conversation's `ListState`, incremental `TranscriptGrouper`,
/// expansion toggles, scroll-to-bottom button, and top-proximity history pagination.
pub struct ChatView {
    chat_id: ChatId,
    workspace_name: SharedString,
    list_state: ListState,
    grouper: TranscriptGrouper,
    items: Vec<TranscriptItem>,
    pending_user_messages: Vec<UserMessageItem>,
    pending_status_label: Option<SharedString>,
    optimistic_turn_started_at_ms: Option<u64>,
    next_optimistic_seq: u64,
    cursor: ViewCursor,
    slots: ViewSlots,
    chat_width: ChatWidthPreference,
    expanded_work_groups: AnimatedDisclosureSet,
    semantic_groups: AnimatedDisclosureSet,
    expanded_tool_steps: AnimatedDisclosureSet,
    expanded_diff_footers: AnimatedDisclosureSet,
    expanded_diff_files: AnimatedDisclosureSet,
    expanded_diff_bodies: HashSet<SharedString>,
    expanded_code_blocks: HashSet<SharedString>,
    hovered_message_row: Option<(SharedString, MessageActionTarget)>,
    show_scroll_to_bottom: bool,
    plan_docked: bool,
    plan_card_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    outline_entries: Vec<OutlineEntry>,
    minimap_turns: Arc<Vec<MinimapTurn>>,
    active_turn_index: Option<usize>,
    pinned_jump_turn: Option<usize>,
    minimap_left_gutter_px: f32,
    minimap_viewport_height_px: f32,
    frame_row_bounds: Rc<RefCell<Vec<(usize, f32, f32)>>>,
    loading_older_history: bool,
    metrics_tracker: TurnMetricsTracker,
    elapsed_ticker: Option<Task<()>>,
    render_count: Cell<usize>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ChatViewEvent> for ChatView {}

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

            let is_following_tail = event.is_following_tail;
            let visible_start = event.visible_range.start;
            let count = event.count;
            let list_handle = list_for_handler.clone();

            // `ListState` holds a mutable `RefCell` borrow while invoking `scroll_handler`, so
            // querying pixel offsets or tail state must be deferred until the handler returns.
            cx.defer(move |cx| {
                let scrolled_to_end = list_handle.is_scrolled_to_end().unwrap_or(true);
                let scroll_top_px = -f32::from(list_handle.scroll_px_offset_for_scrollbar().y);
                let scrollbar_dragging = list_handle.is_scrollbar_dragging();

                let near_top = scroll_top_px <= HISTORY_PREFETCH_THRESHOLD_PX || visible_start <= 3;

                let next_show_button = !is_following_tail && !scrolled_to_end && count > 0;

                entity.update(cx, |this, cx| {
                    let mut should_notify = false;

                    if scrollbar_dragging || is_following_tail {
                        this.pinned_jump_turn = None;
                    }

                    if this.show_scroll_to_bottom != next_show_button {
                        this.show_scroll_to_bottom = next_show_button;
                        should_notify = true;
                    }

                    if this.inline_plan_row_index().is_some() {
                        should_notify = true;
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

        Self {
            chat_id,
            workspace_name: workspace_name.into(),
            list_state,
            grouper: TranscriptGrouper::new(),
            items: Vec::new(),
            pending_user_messages: Vec::new(),
            pending_status_label: None,
            optimistic_turn_started_at_ms: None,
            next_optimistic_seq: 0,
            cursor: ViewCursor::default(),
            slots: ViewSlots::default(),
            chat_width,
            expanded_work_groups: AnimatedDisclosureSet::new(),
            semantic_groups: AnimatedDisclosureSet::new(),
            expanded_tool_steps: AnimatedDisclosureSet::new(),
            expanded_diff_footers: AnimatedDisclosureSet::new(),
            expanded_diff_files: AnimatedDisclosureSet::new(),
            expanded_diff_bodies: HashSet::new(),
            expanded_code_blocks: HashSet::new(),
            hovered_message_row: None,
            show_scroll_to_bottom: false,
            plan_docked: false,
            plan_card_bounds: Rc::new(Cell::new(None)),
            outline_entries: Vec::new(),
            minimap_turns: Arc::new(Vec::new()),
            active_turn_index: None,
            pinned_jump_turn: None,
            minimap_left_gutter_px: 80.0,
            minimap_viewport_height_px: 640.0,
            frame_row_bounds: Rc::new(RefCell::new(Vec::with_capacity(32))),
            loading_older_history: false,
            metrics_tracker: TurnMetricsTracker::default(),
            elapsed_ticker: None,
            render_count: Cell::new(0),
            _subscriptions: vec![theme_sub, locale_sub],
        }
    }

    pub fn chat_id(&self) -> &ChatId {
        &self.chat_id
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

    pub fn row_count(&self) -> usize {
        self.grouper.len()
    }

    pub fn rows(&self) -> &[Arc<PreparedRow>] {
        self.grouper.rows()
    }

    pub fn has_more_history(&self) -> bool {
        self.cursor.start_index > 0
    }

    pub fn is_loading_older_history(&self) -> bool {
        self.loading_older_history
    }

    pub fn show_scroll_to_bottom(&self) -> bool {
        self.show_scroll_to_bottom
    }

    pub fn inline_plan_row_index(&self) -> Option<usize> {
        self.grouper
            .rows()
            .iter()
            .position(|row| matches!(row.as_ref(), PreparedRow::PlanCard(_)))
    }

    pub fn is_plan_docked(&self) -> bool {
        self.plan_docked
    }

    pub fn scroll_to_top(&mut self, cx: &mut Context<Self>) {
        self.pinned_jump_turn = None;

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

        let pixel_delta = delta.pixel_delta(px(20.0));

        self.list_state.scroll_by(-pixel_delta.y);

        cx.notify();
    }

    pub fn reset_render_count(&self) {
        self.render_count.set(0);
    }

    fn clear_pinned_jump(&mut self) {
        self.pinned_jump_turn = None;
    }

    fn emit_minimap_state(&self, cx: &mut Context<Self>) {
        cx.emit(ChatViewEvent::MinimapChanged {
            chat_id: self.chat_id.clone(),
            state: self.minimap_sync_state(),
        });
    }

    fn rebuild_minimap_turns(&mut self, cx: &mut Context<Self>) {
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

    pub fn latest_metrics(&self) -> Option<&ChatTurnMetrics> {
        self.metrics_tracker.latest()
    }

    pub fn render_count(&self) -> usize {
        self.render_count.get()
    }

    pub fn hovered_message_target(&self) -> Option<&MessageActionTarget> {
        self.hovered_message_row.as_ref().map(|(_, target)| target)
    }

    pub fn latest_action_row_index(&self) -> Option<usize> {
        latest_message_action_index(self.grouper.rows())
    }

    pub fn latest_action_target(&self) -> Option<MessageActionTarget> {
        let idx = self.latest_action_row_index()?;

        match self.grouper.get(idx)?.as_ref() {
            PreparedRow::UserMessage(user) if !user.text.is_empty() || user.created_at_ms > 0 => {
                Some(MessageActionTarget::User(user.key.clone()))
            }
            PreparedRow::TurnFooter(footer) => Some(MessageActionTarget::AgentTurn(footer.turn)),
            _ => None,
        }
    }

    /// Returns the single message that should display its bottom quick-action bar.
    ///
    /// When the pointer hovers a historical message with actions, that message exclusively
    /// owns the visible action bar and the latest message hides its bar until hover ends.
    pub fn active_action_target(&self) -> Option<MessageActionTarget> {
        if let Some((_, target)) = &self.hovered_message_row
            && self.target_has_actions(target)
        {
            return Some(target.clone());
        }

        self.latest_action_target()
    }

    pub fn set_message_row_hover(
        &mut self,
        row_key: SharedString,
        target: MessageActionTarget,
        hovered: bool,
        cx: &mut Context<Self>,
    ) {
        let prev_active = self.active_action_target();

        if hovered {
            self.hovered_message_row = Some((row_key, target));
        } else if self
            .hovered_message_row
            .as_ref()
            .is_some_and(|(active_key, _)| active_key == &row_key)
        {
            self.hovered_message_row = None;
        }

        let next_active = self.active_action_target();

        if prev_active != next_active {
            cx.notify();
        }
    }

    fn clear_hovered_message_row(&mut self, cx: &mut Context<Self>) {
        let prev_active = self.active_action_target();

        if self.hovered_message_row.take().is_none() {
            return;
        }

        if prev_active != self.active_action_target() {
            cx.notify();
        }
    }

    fn target_has_actions(&self, target: &MessageActionTarget) -> bool {
        match target {
            MessageActionTarget::User(key) => self.grouper.rows().iter().any(|row| {
                matches!(
                    row.as_ref(),
                    PreparedRow::UserMessage(user)
                        if &user.key == key && (!user.text.is_empty() || user.created_at_ms > 0)
                )
            }),
            MessageActionTarget::AgentTurn(turn) => self.grouper.rows().iter().any(|row| {
                matches!(
                    row.as_ref(),
                    PreparedRow::TurnFooter(footer) if footer.turn == *turn
                )
            }),
        }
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

        if self.slots.phase == ChatPhase::Idle {
            self.slots.phase = ChatPhase::Starting;
        }

        let update = self.reconcile_rows();

        self.apply_list_update(update, false);
        self.list_state.set_follow_mode(FollowMode::Tail);

        self.show_scroll_to_bottom = false;
        self.pinned_jump_turn = None;

        if self.slots.plan.is_empty() {
            self.set_plan_docked(false, cx);
        }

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

            if self.slots.phase == ChatPhase::Starting {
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

    fn should_tick_elapsed(&self) -> bool {
        self.is_turn_active()
            && self.slots.phase != ChatPhase::AwaitingPermission
            && self.slots.pending_permissions.is_empty()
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
        let pending_status = self.active_pending_status();

        self.grouper.reconcile_with_pending(
            &self.items,
            &self.pending_user_messages,
            pending_status.as_ref(),
            &self.slots.plan,
            self.is_turn_active(),
        )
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

        self.cursor = snapshot.cursor;
        self.items = snapshot.items;
        self.slots = snapshot.slots;
        self.hovered_message_row = None;
        self.loading_older_history = false;

        if let Some(started) = self.slots.active_turn_started_at_ms {
            let latest_turn = self.items.last().map_or(1, TranscriptItem::turn);

            self.metrics_tracker.on_turn_start(latest_turn, started);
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
        self.list_state.set_follow_mode(FollowMode::Tail);

        self.show_scroll_to_bottom = false;
        self.pinned_jump_turn = None;

        if self.slots.plan.is_empty() {
            self.set_plan_docked(false, cx);
        }

        self.rebuild_minimap_turns(cx);
        self.sync_elapsed_ticker(cx);

        cx.emit(ChatViewEvent::SlotsChanged {
            chat_id: self.chat_id.clone(),
            phase_changed: prev_phase != self.slots.phase,
            title_changed: prev_title != self.slots.title,
            composer_slots_changed: true,
        });

        cx.notify();
    }

    /// Applies a coalesced batch of `ChatPatch` messages in a single frame with at most one `cx.notify()`.
    pub fn apply_patches_batch(
        &mut self,
        patches: &[ChatPatch],
        cx: &mut Context<Self>,
    ) -> PatchApplySummary {
        let mut summary = PatchApplySummary::default();
        let mut turn_settled_at: Option<u64> = None;
        let mut minimap_turns_dirty = false;

        let now = now_ms();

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

                                    if self
                                        .minimap_turns
                                        .last()
                                        .is_some_and(|turn| turn.assistant_preview.is_none())
                                        && !delta.trim().is_empty()
                                    {
                                        minimap_turns_dirty = true;
                                    }

                                    self.metrics_tracker.on_stream_delta(delta.len(), now);
                                }
                                TranscriptItem::Thought(thought) => {
                                    thought.text.push_str(delta);

                                    summary.items_changed = true;

                                    self.metrics_tracker.on_stream_delta(delta.len(), now);
                                }
                                _ => {}
                            }
                        }
                    }
                    ViewOp::SetStreaming { item_id, streaming } => {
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

                                    if !*streaming {
                                        minimap_turns_dirty = true;
                                    }
                                }
                                TranscriptItem::Thought(thought)
                                    if thought.streaming != *streaming =>
                                {
                                    thought.streaming = *streaming;
                                    summary.items_changed = true;
                                }
                                _ => {}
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
                                match incoming {
                                    TranscriptItem::TurnStatus(status) => {
                                        turn_settled_at = Some(status.ended_at_ms);
                                        self.pending_status_label = None;
                                        self.optimistic_turn_started_at_ms = None;
                                    }
                                    TranscriptItem::UserMessage(user) => {
                                        self.clear_acknowledged_pending(&user.text);
                                    }
                                    TranscriptItem::AssistantMessage(_)
                                    | TranscriptItem::Thought(_)
                                    | TranscriptItem::ToolCall(_) => {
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
                        }
                    }
                    ViewOp::ReplaceSlot { slot } => {
                        self.apply_slot_patch(slot, &mut summary, &mut turn_settled_at, now);
                    }
                }
            }

            self.cursor.revision = patch.to_revision;
        }

        if summary.items_changed || summary.phase_changed {
            let update = self.reconcile_rows();

            self.apply_list_update(update, false);
            self.sync_elapsed_ticker(cx);

            if minimap_turns_dirty {
                self.rebuild_minimap_turns(cx);
            }

            if self.slots.plan.is_empty() {
                self.set_plan_docked(false, cx);
            }
        }

        if summary.phase_changed || summary.title_changed || summary.composer_slots_changed {
            cx.emit(ChatViewEvent::SlotsChanged {
                chat_id: self.chat_id.clone(),
                phase_changed: summary.phase_changed,
                title_changed: summary.title_changed,
                composer_slots_changed: summary.composer_slots_changed,
            });
        }

        if let Some(ended_at_ms) = turn_settled_at
            && let Some(metrics) = self.metrics_tracker.finish_turn(ended_at_ms)
        {
            cx.emit(ChatViewEvent::MetricsChanged {
                chat_id: self.chat_id.clone(),
                metrics: Some(metrics),
            });
        }

        if summary.items_changed || summary.phase_changed || summary.title_changed {
            cx.notify();
        }

        summary
    }

    fn apply_slot_patch(
        &mut self,
        slot: &ViewSlotPatch,
        summary: &mut PatchApplySummary,
        turn_settled_at: &mut Option<u64>,
        now_ms: u64,
    ) {
        match slot {
            ViewSlotPatch::Phase(next_phase) => {
                if self.slots.phase != *next_phase {
                    let was_prompting = matches!(
                        self.slots.phase,
                        ChatPhase::Prompting
                            | ChatPhase::AwaitingPermission
                            | ChatPhase::Cancelling
                    );

                    let still_prompting = matches!(
                        *next_phase,
                        ChatPhase::Prompting
                            | ChatPhase::AwaitingPermission
                            | ChatPhase::Cancelling
                    );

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

                    if was_prompting && !still_prompting {
                        turn_settled_at.get_or_insert(now_ms);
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
                    summary.items_changed = true;
                    summary.composer_slots_changed = true;
                }
            }
            ViewSlotPatch::PendingQuestions(questions) => {
                let next = Some(questions.clone());

                if self.slots.pending_questions != next {
                    self.slots.pending_questions = next;
                    summary.items_changed = true;
                    summary.composer_slots_changed = true;
                }
            }
            ViewSlotPatch::PendingUrlElicitations(urls) => {
                let next = Some(urls.clone());

                if self.slots.pending_url_elicitations != next {
                    self.slots.pending_url_elicitations = next;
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

                if let Some(started) = started_at {
                    let latest_turn = self.items.last().map_or(1, TranscriptItem::turn);

                    self.metrics_tracker.on_turn_start(latest_turn, *started);
                }
            }
            ViewSlotPatch::LastModelActivityAtMs(ts) => {
                self.slots.last_model_activity_at_ms = *ts;
            }
            ViewSlotPatch::Subagents(subagents) => {
                self.slots.subagents = Some(subagents.clone());
            }
            ViewSlotPatch::BackgroundTasks(tasks) => {
                self.slots.background_tasks = Some(tasks.clone());
            }
            ViewSlotPatch::CanBackgroundTools(can_bg) => {
                self.slots.can_background_tools = Some(*can_bg);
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

        self.list_state.scroll_to_end_smooth();

        self.show_scroll_to_bottom = false;

        cx.notify();
    }

    pub fn toggle_work_group(&mut self, key: SharedString, cx: &mut Context<Self>) {
        if self.is_turn_active() {
            self.list_state.pause_following_tail();
        }

        self.expanded_work_groups.toggle(
            key.clone(),
            |this| &mut this.expanded_work_groups,
            |this, key, _cx| this.remeasure_row_by_key(key),
            cx,
        );

        self.remeasure_row_by_key(&key);

        cx.notify();
    }

    pub fn toggle_semantic_group(&mut self, group_id: SharedString, cx: &mut Context<Self>) {
        if self.is_turn_active() {
            self.list_state.pause_following_tail();
        }

        self.semantic_groups.toggle(
            group_id.clone(),
            |this| &mut this.semantic_groups,
            |this, id, _cx| this.remeasure_row_by_prefix(id),
            cx,
        );

        self.remeasure_row_by_prefix(&group_id);

        cx.notify();
    }

    pub fn toggle_tool_step(&mut self, step_id: SharedString, cx: &mut Context<Self>) {
        if self.is_turn_active() {
            self.list_state.pause_following_tail();
        }

        self.expanded_tool_steps.toggle(
            step_id.clone(),
            |this| &mut this.expanded_tool_steps,
            |this, id, _cx| this.remeasure_row_by_prefix(id),
            cx,
        );

        self.remeasure_row_by_prefix(&step_id);

        cx.notify();
    }

    pub fn toggle_diff_footer(&mut self, key: SharedString, cx: &mut Context<Self>) {
        if self.is_turn_active() {
            self.list_state.pause_following_tail();
        }

        self.expanded_diff_footers.toggle(
            key.clone(),
            |this| &mut this.expanded_diff_footers,
            |this, key, _cx| this.remeasure_row_by_key(key),
            cx,
        );

        self.remeasure_row_by_key(&key);

        cx.notify();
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
            .grouper
            .rows()
            .iter()
            .find(|row| row.key() == &key)
            .and_then(|row| match row.as_ref() {
                PreparedRow::TurnFooter(footer) => Some(footer.diff_files.len()),
                _ => None,
            })
            .unwrap_or(0);

        for file_idx in 0..file_count {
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

        cx.notify();
    }

    pub fn toggle_diff_file(&mut self, file_key: SharedString, cx: &mut Context<Self>) {
        if self.is_turn_active() {
            self.list_state.pause_following_tail();
        }

        self.expanded_diff_files.toggle(
            file_key.clone(),
            |this| &mut this.expanded_diff_files,
            |this, id, _cx| this.remeasure_row_by_prefix(id),
            cx,
        );

        self.remeasure_row_by_prefix(&file_key);

        cx.notify();
    }

    pub fn toggle_diff_body(&mut self, card_key: SharedString, cx: &mut Context<Self>) {
        if self.is_turn_active() {
            self.list_state.pause_following_tail();
        }

        if !self.expanded_diff_bodies.remove(&card_key) {
            self.expanded_diff_bodies.insert(card_key.clone());
        }

        self.remeasure_row_by_prefix(&card_key);

        cx.notify();
    }

    pub fn toggle_code_block(&mut self, block_key: SharedString, cx: &mut Context<Self>) {
        if self.is_turn_active() {
            self.list_state.pause_following_tail();
        }

        if !self.expanded_code_blocks.remove(&block_key) {
            self.expanded_code_blocks.insert(block_key.clone());
        }

        self.remeasure_row_by_prefix(&block_key);

        cx.notify();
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
        if let Some(pos) = self.grouper.rows().iter().position(|row| row.key() == key) {
            self.list_state.remeasure_items(Range {
                start: pos,
                end: pos + 1,
            });
        }
    }

    fn remeasure_row_by_prefix(&self, derived_key: &str) {
        if let Some(pos) = self
            .grouper
            .rows()
            .iter()
            .position(|row| derived_key.starts_with(row.key().as_ref()))
        {
            self.list_state.remeasure_items(Range {
                start: pos,
                end: pos + 1,
            });
        }
    }

    fn render_row(
        &self,
        index: usize,
        entity: Entity<Self>,
        pending_highlights: &mut Vec<HighlightRequest>,
        cx: &App,
    ) -> AnyElement {
        let Some(row) = self.grouper.get(index).cloned() else {
            return div().into_any_element();
        };

        let active_target = self.active_action_target();

        let agent_hover_target = match row.as_ref() {
            PreparedRow::AssistantMarkdown(assistant) => {
                Some((assistant.key.clone(), assistant.turn))
            }
            PreparedRow::WorkGroup(work) => Some((work.key.clone(), work.turn)),
            PreparedRow::TurnFooter(footer) => Some((footer.key.clone(), footer.turn)),
            _ => None,
        };

        let content = match row.as_ref() {
            PreparedRow::UserMessage(user) => {
                let entity_hover = entity.clone();
                let entity_copy = entity.clone();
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

                render_user_bubble(
                    user,
                    now_ms(),
                    show_actions,
                    on_hover,
                    Some(Rc::new(move |text, _window, cx| {
                        entity_copy.update(cx, |_this, cx| {
                            cx.emit(ChatViewEvent::CopyText(text));
                        });
                    })),
                    cx,
                )
            }
            PreparedRow::PlanCard(plan_card) => {
                let tracker = Rc::clone(&self.plan_card_bounds);

                div()
                    .relative()
                    .w_full()
                    .child(render_plan_card(plan_card, cx))
                    .child(
                        canvas(
                            move |bounds, _window, _cx| {
                                tracker.set(Some(bounds));
                            },
                            |_bounds, _state, _window, _cx| {},
                        )
                        .absolute()
                        .inset_0(),
                    )
                    .into_any_element()
            }
            PreparedRow::AssistantMarkdown(assistant) => {
                let entity_copy = entity.clone();
                let entity_expand = entity.clone();

                let md_ctx = MarkdownRenderContext {
                    row_key: assistant.key.as_ref(),
                    expanded_code_blocks: &self.expanded_code_blocks,
                    on_copy_code: Some(Rc::new(move |code, _window, cx| {
                        entity_copy.update(cx, |_this, cx| {
                            cx.emit(ChatViewEvent::CopyText(code));
                        });
                    })),
                    on_toggle_code_expand: Some(Rc::new(move |block_key, _window, cx| {
                        entity_expand.update(cx, |this, cx| {
                            this.toggle_code_block(block_key, cx);
                        });
                    })),
                };

                div()
                    .w_full()
                    .py(px(4.0))
                    .child(render_markdown_blocks(
                        &assistant.blocks,
                        &md_ctx,
                        pending_highlights,
                        cx,
                    ))
                    .into_any_element()
            }
            PreparedRow::WorkGroup(work) => {
                let entity_group = entity.clone();
                let entity_semantic = entity.clone();
                let entity_step = entity.clone();
                let entity_diff_body = entity.clone();
                let entity_copy = entity.clone();
                let entity_open = entity.clone();
                let entity_reveal = entity.clone();

                let wg_ctx = WorkGroupRenderContext {
                    now_ms: now_ms(),
                    expanded_groups: &self.expanded_work_groups,
                    semantic_groups: &self.semantic_groups,
                    expanded_steps: &self.expanded_tool_steps,
                    expanded_diff_bodies: &self.expanded_diff_bodies,
                    on_toggle_group: Some(Rc::new(move |key, _window, cx| {
                        entity_group.update(cx, |this, cx| {
                            this.toggle_work_group(key, cx);
                        });
                    })),
                    on_toggle_semantic_group: Some(Rc::new(move |id, _window, cx| {
                        entity_semantic.update(cx, |this, cx| {
                            this.toggle_semantic_group(id, cx);
                        });
                    })),
                    on_toggle_step: Some(Rc::new(move |id, _window, cx| {
                        entity_step.update(cx, |this, cx| {
                            this.toggle_tool_step(id, cx);
                        });
                    })),
                    on_toggle_diff_body: Some(Rc::new(move |key, _window, cx| {
                        entity_diff_body.update(cx, |this, cx| {
                            this.toggle_diff_body(key, cx);
                        });
                    })),
                    on_copy_output: Some(Rc::new(move |text, _window, cx| {
                        entity_copy.update(cx, |_this, cx| {
                            cx.emit(ChatViewEvent::CopyText(text));
                        });
                    })),
                    on_open_file: Some(Rc::new(move |path, _window, cx| {
                        entity_open.update(cx, |_this, cx| {
                            cx.emit(ChatViewEvent::OpenFile(path));
                        });
                    })),
                    on_reveal_file: Some(Rc::new(move |path, _window, cx| {
                        entity_reveal.update(cx, |_this, cx| {
                            cx.emit(ChatViewEvent::RevealFile(path));
                        });
                    })),
                };

                render_work_group(work, &wg_ctx, pending_highlights, cx)
            }
            PreparedRow::TurnFooter(footer) => {
                let entity_toggle = entity.clone();
                let entity_review = entity.clone();
                let entity_file = entity.clone();
                let entity_diff_body = entity.clone();
                let entity_copy = entity.clone();
                let entity_open = entity.clone();
                let entity_reveal = entity.clone();
                let entity_fork = entity.clone();

                let show_actions =
                    active_target.as_ref() == Some(&MessageActionTarget::AgentTurn(footer.turn));

                let footer_ctx = TurnFooterRenderContext {
                    now_ms: now_ms(),
                    show_actions,
                    expanded_diff_footers: &self.expanded_diff_footers,
                    expanded_diff_files: &self.expanded_diff_files,
                    expanded_diff_bodies: &self.expanded_diff_bodies,
                    on_toggle_footer: Some(Rc::new(move |key, _window, cx| {
                        entity_toggle.update(cx, |this, cx| {
                            this.toggle_diff_footer(key, cx);
                        });
                    })),
                    on_review_footer: Some(Rc::new(move |key, _window, cx| {
                        entity_review.update(cx, |this, cx| {
                            this.review_diff_footer(key, cx);
                        });
                    })),
                    on_toggle_file: Some(Rc::new(move |file_key, _window, cx| {
                        entity_file.update(cx, |this, cx| {
                            this.toggle_diff_file(file_key, cx);
                        });
                    })),
                    on_toggle_diff_body: Some(Rc::new(move |card_key, _window, cx| {
                        entity_diff_body.update(cx, |this, cx| {
                            this.toggle_diff_body(card_key, cx);
                        });
                    })),
                    on_copy: Some(Rc::new(move |text, _window, cx| {
                        entity_copy.update(cx, |_this, cx| {
                            cx.emit(ChatViewEvent::CopyText(text));
                        });
                    })),
                    on_open_file: Some(Rc::new(move |path, _window, cx| {
                        entity_open.update(cx, |_this, cx| {
                            cx.emit(ChatViewEvent::OpenFile(path));
                        });
                    })),
                    on_reveal_file: Some(Rc::new(move |path, _window, cx| {
                        entity_reveal.update(cx, |_this, cx| {
                            cx.emit(ChatViewEvent::RevealFile(path));
                        });
                    })),
                    on_fork: Some(Rc::new(move |turn, _window, cx| {
                        entity_fork.update(cx, |this, cx| {
                            cx.emit(ChatViewEvent::ForkTurn {
                                chat_id: this.chat_id.clone(),
                                turn,
                            });
                        });
                    })),
                };

                render_turn_footer(footer, &footer_ctx, pending_highlights, cx)
            }
            PreparedRow::TurnInterrupted(interrupted) => {
                render_turn_interrupted_row(interrupted, cx)
            }
            PreparedRow::Notice(notice) => render_notice_row(notice, cx),
            PreparedRow::QuestionAnswer(qa) => render_question_answer_row(qa, cx),
            PreparedRow::SubagentGroup(group) => render_subagent_group_row(group, cx),
            PreparedRow::BackgroundTaskGroup(group) => render_background_task_group_row(group, cx),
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
                        let duration = format_elapsed_duration(now_ms().saturating_sub(started_at));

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

        match self.chat_width {
            ChatWidthPreference::Comfortable => {
                column = column.max_w(px(CHAT_WIDTH_COMFORTABLE_PX as f32));
            }
            ChatWidthPreference::Wide => {
                column = column.max_w(px(CHAT_WIDTH_WIDE_PX as f32));
            }
            ChatWidthPreference::Full => {}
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

        if self.minimap_turns.len() >= MINIMAP_MIN_TURNS {
            let row_bounds = Rc::clone(&self.frame_row_bounds);

            wrapper = wrapper.relative().child(
                canvas(
                    move |bounds, _window, _cx| {
                        row_bounds.borrow_mut().push((
                            index,
                            f32::from(bounds.top()),
                            f32::from(bounds.bottom()),
                        ));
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

        let has_plan_card = self.inline_plan_row_index().is_some();

        if !has_plan_card && self.plan_docked {
            let weak_self = cx.weak_entity();

            cx.defer(move |cx| {
                let _ = weak_self.update(cx, |this, cx| {
                    this.set_plan_docked(false, cx);
                });
            });
        }

        let theme = cx.theme();
        let entity = cx.entity();

        if self.grouper.is_empty() && !self.loading_older_history {
            return div()
                .relative()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .size_full()
                .px(px(24.0))
                .child(
                    div()
                        .text_size(px(13.5))
                        .text_color(theme.fg_muted)
                        .child(tr!(
                            cx,
                            "chat.empty_prompt_hint",
                            workspace = self.workspace_name.as_ref()
                        )),
                )
                .into_any_element();
        }

        let list_entity = entity.clone();

        let transcript_list = list(self.list_state.clone(), move |ix, _window, cx| {
            let mut pending = Vec::new();

            let element =
                list_entity
                    .read(cx)
                    .render_row(ix, list_entity.clone(), &mut pending, cx);

            if !pending.is_empty() {
                dispatch_highlight_requests(pending, list_entity.downgrade(), cx);
            }

            element
        })
        .size_full()
        .pt(px(12.0))
        .pb(px(20.0));

        let mut container = div()
            .id("chat-view-container")
            .relative()
            .size_full()
            .overflow_hidden()
            .on_scroll(cx.listener(|this, _event: &ScrollEvent, _window, _cx| {
                this.clear_pinned_jump();
            }))
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                if !*hovered {
                    this.clear_hovered_message_row(cx);
                }
            }));

        let track_minimap = self.minimap_turns.len() >= MINIMAP_MIN_TURNS;

        if has_plan_card || track_minimap {
            let reset_tracker = Rc::clone(&self.plan_card_bounds);
            let reset_rows = Rc::clone(&self.frame_row_bounds);

            container = container.child(
                canvas(
                    move |_bounds, _window, _cx| {
                        if has_plan_card {
                            reset_tracker.set(None);
                        }

                        if track_minimap {
                            reset_rows.borrow_mut().clear();
                        }
                    },
                    |_bounds, _state, _window, _cx| {},
                )
                .absolute()
                .size_0(),
            );
        }

        container = container.child(transcript_list);

        if has_plan_card || track_minimap {
            let read_tracker = Rc::clone(&self.plan_card_bounds);
            let read_rows = Rc::clone(&self.frame_row_bounds);
            let list_handle = self.list_state.clone();
            let weak_probe = cx.weak_entity();

            container = container.child(
                canvas(
                    move |viewport_bounds, _window, cx| {
                        if viewport_bounds.size.height <= px(0.0) {
                            return;
                        }

                        let Some(entity) = weak_probe.upgrade() else {
                            return;
                        };

                        if has_plan_card {
                            let visible = read_tracker.get().is_some_and(|card_bounds| {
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

                            let content_w = match chat_width {
                                ChatWidthPreference::Comfortable => {
                                    (viewport_w - 48.0).clamp(0.0, CHAT_WIDTH_COMFORTABLE_PX as f32)
                                }
                                ChatWidthPreference::Wide => {
                                    (viewport_w - 48.0).clamp(0.0, CHAT_WIDTH_WIDE_PX as f32)
                                }
                                ChatWidthPreference::Full => (viewport_w - 48.0).max(0.0),
                            };

                            let left_gutter_px = ((viewport_w - content_w) * 0.5).max(0.0);

                            let scroll_top_px =
                                -f32::from(list_handle.scroll_px_offset_for_scrollbar().y);

                            let max_scroll_px = f32::from(list_handle.max_offset_for_scrollbar().y);
                            let is_following_tail = list_handle.is_following_tail();

                            let rows_ref = read_rows.borrow();

                            let next_active = resolve_active_turn_index(&ActiveTurnQuery {
                                turns: &turns,
                                prepainted_rows: &rows_ref,
                                viewport_top: f32::from(viewport_bounds.top()),
                                viewport_bottom: f32::from(viewport_bounds.bottom()),
                                scroll_top_px,
                                max_scroll_px,
                                is_following_tail,
                                has_more_history,
                                pinned_jump_turn,
                            });

                            drop(rows_ref);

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

        container = container.child(Scrollbar::for_list(self.list_state.clone()));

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
            let btn_surface = if theme.is_dark() {
                theme.bg_popover
            } else {
                theme.bg_panel
            };

            let hover_bg = theme.bg_control_hover;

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
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(28.0))
                            .rounded_full()
                            .border_1()
                            .border_color(theme.border_subtle)
                            .bg(btn_surface)
                            .shadow(theme.shadow_card.clone())
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover_bg))
                            .on_click(cx.listener(|this, _event: &ClickEvent, _window, cx| {
                                this.scroll_to_bottom(cx);
                            }))
                            .child(
                                Icon::new(IconName::ArrowDown)
                                    .size(px(14.0))
                                    .color(theme.fg_secondary),
                            ),
                    ),
            );
        }

        container.into_any_element()
    }
}

fn render_notice_row(notice: &NoticeRow, cx: &App) -> AnyElement {
    let theme = cx.theme();

    let (icon, fg, bg) = match notice.level {
        NoticeLevel::Info => (IconName::Info, theme.fg_secondary, theme.bg_control),
        NoticeLevel::Warning => (IconName::TriangleAlert, theme.warn, theme.warn_soft),
        NoticeLevel::Error => (IconName::CircleAlert, theme.danger, theme.danger_soft),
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
        .child(div().flex_1().min_w_0().child(notice.message.clone()))
        .into_any_element()
}

fn render_question_answer_row(qa: &QuestionAnswerRow, cx: &App) -> AnyElement {
    let theme = cx.theme();

    let outcome_label = match qa.outcome {
        QuestionAnswerOutcome::Answered => "Answered",
        QuestionAnswerOutcome::Accepted => "Accepted",
        QuestionAnswerOutcome::Declined => "Declined",
        QuestionAnswerOutcome::Cancelled => "Cancelled",
    };

    let mut body = div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .w_full()
        .my(px(6.0))
        .px(px(12.0))
        .py(px(8.0))
        .rounded(px(10.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_panel)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_secondary)
                .child(
                    qa.title
                        .clone()
                        .unwrap_or_else(|| SharedString::from("Response")),
                )
                .child(div().text_color(theme.fg_muted).child(outcome_label)),
        );

    for entry in &qa.entries {
        body = body.child(
            div()
                .flex()
                .items_baseline()
                .gap(px(6.0))
                .text_size(px(12.5))
                .child(
                    div()
                        .text_color(theme.fg_muted)
                        .child(entry.question.clone()),
                )
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_primary)
                        .child(entry.answer.clone()),
                ),
        );
    }

    body.into_any_element()
}

fn render_subagent_group_row(group: &SubagentGroupRow, cx: &App) -> AnyElement {
    let theme = cx.theme();

    let mut col = div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .w_full()
        .my(px(6.0))
        .pl(px(10.0))
        .border_l_2()
        .border_color(theme.border_subtle);

    for entry in &group.entries {
        let icon: AnyElement = match entry.status {
            SubagentStatus::Pending | SubagentStatus::Running => Spinner::new()
                .size(px(12.0))
                .color(theme.accent)
                .into_any_element(),
            SubagentStatus::Completed => Icon::new(IconName::CircleCheck)
                .size(px(12.0))
                .color(theme.ok)
                .into_any_element(),
            SubagentStatus::Failed => Icon::new(IconName::CircleAlert)
                .size(px(12.0))
                .color(theme.danger)
                .into_any_element(),
            _ => Icon::new(IconName::Bot)
                .size(px(12.0))
                .color(theme.fg_muted)
                .into_any_element(),
        };

        let mut row = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .text_size(px(12.5))
            .child(icon)
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_secondary)
                    .child(entry.label.clone()),
            );

        if let Some(detail) = &entry.detail {
            row = row.child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_color(theme.fg_muted)
                    .child(detail.clone()),
            );
        }

        col = col.child(row);
    }

    col.into_any_element()
}

fn render_background_task_group_row(group: &BackgroundTaskGroupRow, cx: &App) -> AnyElement {
    let theme = cx.theme();

    let mut col = div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .w_full()
        .my(px(6.0))
        .pl(px(10.0))
        .border_l_2()
        .border_color(theme.border_subtle);

    for entry in &group.entries {
        let icon: AnyElement = match entry.status {
            BackgroundTaskStatus::Pending
            | BackgroundTaskStatus::Running
            | BackgroundTaskStatus::Stopping => Spinner::new()
                .size(px(12.0))
                .color(theme.accent)
                .into_any_element(),
            BackgroundTaskStatus::Completed => Icon::new(IconName::CircleCheck)
                .size(px(12.0))
                .color(theme.ok)
                .into_any_element(),
            BackgroundTaskStatus::Failed => Icon::new(IconName::CircleAlert)
                .size(px(12.0))
                .color(theme.danger)
                .into_any_element(),
            _ => Icon::new(IconName::Terminal)
                .size(px(12.0))
                .color(theme.fg_muted)
                .into_any_element(),
        };

        let mut row = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .text_size(px(12.5))
            .child(icon)
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_secondary)
                    .child(entry.label.clone()),
            );

        if let Some(detail) = &entry.detail {
            row = row.child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_color(theme.fg_muted)
                    .child(detail.clone()),
            );
        }

        col = col.child(row);
    }

    col.into_any_element()
}

fn render_turn_interrupted_row(row: &TurnInterruptedRow, cx: &App) -> AnyElement {
    let theme = cx.theme();

    div()
        .debug_selector({
            let key = row.key.clone();

            move || format!("turn-interrupted:{key}")
        })
        .flex()
        .items_center()
        .gap(px(6.0))
        .w_full()
        .my(px(4.0))
        .px(px(10.0))
        .py(px(6.0))
        .rounded(px(8.0))
        .bg(theme.bg_control)
        .text_size(px(12.5))
        .line_height(px(18.0))
        .text_color(theme.fg_muted)
        .child(
            Icon::new(IconName::Square)
                .size(px(11.0))
                .color(theme.fg_muted),
        )
        .child(tr!(cx, "chat.interrupted"))
        .into_any_element()
}

fn latest_message_action_index(rows: &[Arc<PreparedRow>]) -> Option<usize> {
    for (idx, row) in rows.iter().enumerate().rev() {
        match row.as_ref() {
            PreparedRow::TurnFooter(_) | PreparedRow::UserMessage(_) => return Some(idx),
            PreparedRow::AssistantMarkdown(_) | PreparedRow::WorkGroup(_) => return None,
            PreparedRow::PlanCard(_)
            | PreparedRow::TurnInterrupted(_)
            | PreparedRow::Notice(_)
            | PreparedRow::QuestionAnswer(_)
            | PreparedRow::SubagentGroup(_)
            | PreparedRow::BackgroundTaskGroup(_)
            | PreparedRow::PendingStatus(_) => continue,
        }
    }

    None
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}
