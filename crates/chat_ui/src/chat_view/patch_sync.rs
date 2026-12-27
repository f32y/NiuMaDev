//! Snapshot/patch ingestion, streaming frame pacing, optimistic turns, minimap sync, and caches.

use std::mem;
use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{AnyWindowHandle, AppContext, Context, SharedString};
use nmd_base::format::truncate_chars_plain;
use nmd_base::id::{BackgroundTaskId, TranscriptItemId};
use nmd_chat_core::{
    PagePrependRequest, PatchApplyResult, PrependOutcome, PrependRejectReason, SlotKind,
    WindowItemEdit, WindowPatchDelta,
};
use nmd_protocol::chat::{
    AssistantMessageItem, BlobRef, ChatPatch, ChatPhase, ChatSnapshot, ChatTurnMetrics,
    FileReference, QueuedPromptItem, ToolCallStatus, ToolCallType, TranscriptItem, UserMessageItem,
    ViewOp, ViewSlotPatch, derive_last_chat_activity_at_ms, transcript_item_activity_at_ms,
};
use nmd_protocol::state::{ChatWidthPreference, FrameRateLimit};
use nmd_ui::StreamFadeItemState;
use rustc_hash::FxHashSet;
use smallvec::SmallVec;

use super::{
    ChatView, ChatViewEvent, InFlightAssistantParse, MessageActionTarget, PatchApplySummary,
    PendingAssistantParse, PreparsedHistoryPage, now_ms,
};
use crate::background_task_card::BackgroundTaskOutputState;
use crate::grouper::{
    AssistantParseJob, AssistantParseMode, AssistantParsedResult, GrouperUpdate, PreparedRow,
    PreparsedChatSnapshot, PreparsedTranscriptMarkdown,
};
use crate::minimap::{derive_loaded_minimap_turns_cached, merge_outline_with_loaded_turns};
use crate::utils::sync_elapsed_ticker;

fn queued_answer_ids(queue: &[QueuedPromptItem]) -> SmallVec<[&str; 4]> {
    let mut ids: SmallVec<[_; 4]> = queue
        .iter()
        .filter_map(|item| item.async_question_message_id.as_deref())
        .collect();
    // Reordering replies does not change the badges or actions on their question rows.
    ids.sort_unstable();
    ids
}

fn owned_queued_answer_ids(queue: &[QueuedPromptItem]) -> SmallVec<[String; 4]> {
    queued_answer_ids(queue)
        .into_iter()
        .map(str::to_owned)
        .collect()
}

struct PatchBatchEffects {
    summary: PatchApplySummary,
    turn_settled: bool,
    media_may_have_changed: bool,
    user_message_arrived: bool,
    metrics_changed: bool,
    queued_answers_changed: bool,
    minimap_turns_dirty: bool,
    items_truncated: bool,
    batch_activity_at_ms: Option<u64>,
    batch_tail_streaming_only: bool,
    touched_tail_streaming: bool,
    fade_now: Instant,
    fade_duration_ms: u64,
}

impl PatchBatchEffects {
    fn new(tail_streaming_only: bool, fade_now: Instant, fade_duration_ms: u64) -> Self {
        Self {
            summary: PatchApplySummary::default(),
            turn_settled: false,
            media_may_have_changed: false,
            user_message_arrived: false,
            metrics_changed: false,
            queued_answers_changed: false,
            minimap_turns_dirty: false,
            items_truncated: false,
            batch_activity_at_ms: None,
            batch_tail_streaming_only: tail_streaming_only,
            touched_tail_streaming: false,
            fade_now,
            fade_duration_ms,
        }
    }

    fn bump_activity(&mut self, ts: u64) {
        if ts > 0 {
            self.batch_activity_at_ms = Some(self.batch_activity_at_ms.map_or(ts, |p| p.max(ts)));
        }
    }
}

enum PreDeleteSnapshot {
    None,
    SingleInWindow {
        removed_assistant_ids: SmallVec<[TranscriptItemId; 2]>,
        removed_user_ids: SmallVec<[TranscriptItemId; 2]>,
        removed_had_tool_diffs: bool,
        removed_touched_turn_message: bool,
        had_later_user_row: bool,
    },
    Fallback {
        pre_assistant_ids: Vec<TranscriptItemId>,
    },
}

fn stream_item_info(item: &TranscriptItem) -> Option<(&TranscriptItemId, &str, bool, bool)> {
    match item {
        TranscriptItem::AssistantMessage(msg) => {
            Some((&msg.id, msg.text.as_str(), msg.streaming, true))
        }
        TranscriptItem::Thought(thought) => {
            Some((&thought.id, thought.text.as_str(), thought.streaming, false))
        }
        _ => None,
    }
}

fn item_has_tool_diffs(item: &TranscriptItem) -> bool {
    matches!(
        item,
        TranscriptItem::ToolCall(tool) if tool.diffs.as_ref().is_some_and(|d| !d.is_empty())
    )
}

fn find_assistant_item<'a>(
    items: &'a [TranscriptItem],
    item_id: &TranscriptItemId,
) -> Option<(usize, &'a AssistantMessageItem)> {
    items
        .iter()
        .enumerate()
        .rev()
        .find_map(|(idx, item)| match item {
            TranscriptItem::AssistantMessage(msg) if &msg.id == item_id => {
                Some((idx, msg.as_ref()))
            }
            _ => None,
        })
}

impl ChatView {
    pub(super) fn clear_pinned_jump(&mut self) {
        self.viewport.pinned_jump_turn = None;
    }

    pub(super) fn emit_minimap_state(&self, cx: &mut Context<Self>) {
        if self.compact_subagent_mode {
            return;
        }

        cx.emit(ChatViewEvent::MinimapChanged {
            chat_id: self.chat_id.clone(),
            state: self.minimap_sync_state(),
        });
    }

    pub(super) fn rebuild_minimap_turns(&mut self, cx: &mut Context<Self>) {
        if self.compact_subagent_mode {
            return;
        }

        let loaded = derive_loaded_minimap_turns_cached(
            self.transcript.grouper.rows(),
            &self.row_cache.user_seq_by_id,
            &mut self.viewport.minimap_preview_cache,
        );

        let merged = merge_outline_with_loaded_turns(
            &self.viewport.outline_entries,
            &loaded,
            self.transcript.window.first_seq(),
        );
        let turns_changed = *self.viewport.minimap_turns != merged;
        let prev_len = self.viewport.minimap_turns.len();

        if turns_changed {
            self.viewport.minimap_turns = Rc::from(merged);
            if self.viewport.minimap_turns.len() > prev_len {
                self.viewport.pinned_jump_turn = None;
            }
        }

        let next_active = if self.viewport.minimap_turns.is_empty() {
            None
        } else if self.list_state.is_following_tail()
            || self.viewport.active_turn_index.is_none()
            || self.viewport.minimap_turns.len() > prev_len
        {
            Some(self.viewport.minimap_turns.len() - 1)
        } else {
            self.viewport
                .active_turn_index
                .map(|idx| idx.min(self.viewport.minimap_turns.len() - 1))
        };

        let active_changed = self.viewport.active_turn_index != next_active;
        self.viewport.active_turn_index = next_active;

        if turns_changed || active_changed {
            self.emit_minimap_state(cx);
        }
    }

    /// Updates only the final minimap turn's `assistant_preview` when no user turns changed,
    /// avoiding full loaded/outline turn rebuilds during streaming or reply finalization.
    fn try_update_tail_minimap_preview(&mut self, cx: &mut Context<Self>) -> bool {
        if self.compact_subagent_mode {
            return true;
        }
        let Some(last_turn) = self.viewport.minimap_turns.last() else {
            return false;
        };
        let Some(last_user_row_ix) = last_turn.row_index else {
            return false;
        };

        let rows = self.transcript.grouper.rows();
        let matches_last_user = rows.get(last_user_row_ix).is_some_and(|row| {
            matches!(row.as_ref(), PreparedRow::UserMessage(u) if u.item_id == last_turn.item_id)
        });

        if !matches_last_user
            || rows[last_user_row_ix + 1..]
                .iter()
                .any(|row| matches!(row.as_ref(), PreparedRow::UserMessage(_)))
        {
            return false;
        }

        let next_preview =
            rows[last_user_row_ix + 1..]
                .iter()
                .rev()
                .find_map(|row| match row.as_ref() {
                    PreparedRow::AssistantMarkdown(assistant) => assistant.preview_text.clone(),
                    _ => None,
                });

        if last_turn.assistant_preview != next_preview {
            let mut next_turns = self.viewport.minimap_turns.to_vec();
            if let Some(tail) = next_turns.last_mut() {
                tail.assistant_preview = next_preview;
            }
            self.viewport.minimap_turns = Rc::from(next_turns);
            self.emit_minimap_state(cx);
        }

        true
    }

    pub(super) fn apply_minimap_probe(
        &mut self,
        next_active: Option<usize>,
        left_gutter_px: f32,
        viewport_height_px: f32,
        cx: &mut Context<Self>,
    ) {
        let active_changed = self.viewport.active_turn_index != next_active;
        let gutter_changed = (self.viewport.minimap_left_gutter_px - left_gutter_px).abs() >= 1.0;
        let height_changed =
            (self.viewport.minimap_viewport_height_px - viewport_height_px).abs() >= 1.0;

        if !active_changed && !gutter_changed && !height_changed {
            return;
        }

        self.viewport.active_turn_index = next_active;
        self.viewport.minimap_left_gutter_px = left_gutter_px;
        self.viewport.minimap_viewport_height_px = viewport_height_px;
        self.emit_minimap_state(cx);
    }

    pub(super) fn set_plan_docked(&mut self, docked: bool, cx: &mut Context<Self>) {
        if self.viewport.plan_docked != docked {
            self.viewport.plan_docked = docked;
            cx.emit(ChatViewEvent::PlanDockedChanged {
                chat_id: self.chat_id.clone(),
                docked,
            });
        }
    }

    pub(super) fn set_subagents_docked(&mut self, docked: bool, cx: &mut Context<Self>) {
        if !self.compact_subagent_mode && self.viewport.subagents_docked != docked {
            self.viewport.subagents_docked = docked;
            cx.emit(ChatViewEvent::SubagentsDockedChanged {
                chat_id: self.chat_id.clone(),
                docked,
            });
        }
    }

    pub fn latest_metrics(&self) -> Option<&ChatTurnMetrics> {
        self.transcript.window.slots().turn_metrics.as_ref()
    }

    pub fn render_count(&self) -> usize {
        self.stream.render_count.get()
    }

    pub fn latest_action_row_index(&self) -> Option<usize> {
        self.row_cache.latest_action_row_index
    }

    pub fn latest_action_target(&self) -> Option<MessageActionTarget> {
        self.row_cache
            .latest_action_target(&self.transcript.grouper)
    }

    /// Returns the single message that should display its bottom quick-action bar.
    ///
    /// User bubbles only reveal their action bar while hovered. When idle after a completed
    /// assistant turn, that latest turn footer keeps its bar visible until another row is hovered.
    pub fn active_action_target(&self) -> Option<MessageActionTarget> {
        self.row_cache.active_action_target.clone()
    }

    pub fn set_message_row_hover(
        &mut self,
        row_key: SharedString,
        target: MessageActionTarget,
        hovered: bool,
        cx: &mut Context<Self>,
    ) {
        let prev_active = self.row_cache.active_action_target.clone();

        if hovered {
            self.row_cache.hovered_message_row = Some((row_key, target));
        } else if self
            .row_cache
            .hovered_message_row
            .as_ref()
            .is_some_and(|(active_key, _)| active_key == &row_key)
        {
            self.row_cache.hovered_message_row = None;
        }

        let next_active = self
            .row_cache
            .compute_active_action_target(&self.transcript.grouper);

        if prev_active != next_active {
            self.row_cache.active_action_target = next_active;
            cx.notify();
        }
    }

    pub(super) fn clear_hovered_message_row(&mut self, cx: &mut Context<Self>) {
        if self.row_cache.hovered_message_row.take().is_none() {
            return;
        }

        let next_active = self
            .row_cache
            .compute_active_action_target(&self.transcript.grouper);

        if self.row_cache.active_action_target != next_active {
            self.row_cache.active_action_target = next_active;
            cx.notify();
        }
    }

    pub(super) fn turn_reply_preview(&self, turn: u32) -> Option<SharedString> {
        let preview = self
            .transcript
            .grouper
            .rows()
            .iter()
            .rev()
            .find_map(|row| match row.as_ref() {
                PreparedRow::AssistantMarkdown(a) if a.turn == turn => a.preview_text.as_deref(),
                _ => None,
            })?;
        let truncated = truncate_chars_plain(preview, 120);
        (!truncated.is_empty()).then(|| SharedString::from(truncated))
    }

    /// Joins and copies all assistant reply text belonging to `turn`, offloading large
    /// (>64-line or >16 KiB) merges to the background executor so footer clicks stay responsive.
    pub(super) fn copy_turn_replies(&mut self, turn: u32, cx: &mut Context<Self>) {
        const SYNC_COPY_MAX_LINES: usize = 64;
        const SYNC_COPY_MAX_BYTES: usize = 16 * 1024;

        let parts: Vec<&str> = self
            .transcript
            .window
            .items()
            .iter()
            .filter_map(|item| match item {
                TranscriptItem::AssistantMessage(msg)
                    if msg.turn == turn && !msg.text.is_empty() =>
                {
                    Some(msg.text.as_str())
                }
                _ => None,
            })
            .collect();

        if parts.is_empty() {
            return;
        }

        let total_bytes: usize = parts.iter().map(|part| part.len()).sum();

        let within_sync_budget = total_bytes <= SYNC_COPY_MAX_BYTES
            && parts
                .iter()
                .flat_map(|p| p.lines())
                .take(SYNC_COPY_MAX_LINES + 1)
                .count()
                <= SYNC_COPY_MAX_LINES;

        if within_sync_budget {
            let joined = if parts.len() == 1 {
                SharedString::from(parts[0].to_string())
            } else {
                SharedString::from(parts.join("\n\n"))
            };

            cx.emit(ChatViewEvent::CopyText(joined));
            cx.emit(ChatViewEvent::FocusComposer);

            return;
        }

        let owned_parts: Vec<String> = parts.into_iter().map(str::to_owned).collect();
        let bg_task =
            cx.background_spawn(async move { SharedString::from(owned_parts.join("\n\n")) });

        cx.spawn(async move |this, cx| {
            let joined = bg_task.await;
            let _ = this.update(cx, |_this, cx| {
                cx.emit(ChatViewEvent::CopyText(joined));
                cx.emit(ChatViewEvent::FocusComposer);
            });
        })
        .detach();
    }

    pub(super) fn is_latest_turn(&self, turn: u32) -> bool {
        let max_item = self
            .transcript
            .window
            .items()
            .iter()
            .map(TranscriptItem::turn)
            .max()
            .unwrap_or(turn);

        let max_pending = self
            .transcript
            .pending_user_messages
            .iter()
            .map(|msg| msg.turn)
            .max()
            .unwrap_or(0);

        let max_outline = self
            .viewport
            .outline_entries
            .iter()
            .map(|entry| entry.turn)
            .max()
            .unwrap_or(0);

        turn >= max_item.max(max_pending).max(max_outline)
    }

    pub fn chat_width(&self) -> ChatWidthPreference {
        self.chat_width
    }

    pub fn set_chat_width(&mut self, width: ChatWidthPreference, cx: &mut Context<Self>) {
        if self.chat_width != width {
            self.chat_width = width;
            self.list_state.remeasure();
            cx.notify();
        }
    }

    pub fn is_turn_active(&self) -> bool {
        self.transcript.is_turn_active()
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
        self.transcript.next_optimistic_seq = self.transcript.next_optimistic_seq.saturating_add(1);
        let id = TranscriptItemId::from(format!(
            "optimistic-user-{}",
            self.transcript.next_optimistic_seq
        ));
        let created_at = now_ms();

        let next_turn = self
            .transcript
            .window
            .items()
            .last()
            .map_or(1, |item| item.turn().saturating_add(1));

        self.transcript.pending_user_messages.push(UserMessageItem {
            id: id.clone(),
            turn: next_turn,
            text,
            attachments,
            references: (!references.is_empty()).then_some(references),
            async_question_replies: None,
            created_at_ms: created_at,
        });

        self.transcript.pending_status_label = status_label;
        self.transcript.optimistic_turn_started_at_ms = Some(created_at);

        let current_phase = self.transcript.window.slots().phase;

        let next_optimistic_phase = match current_phase {
            ChatPhase::Idle | ChatPhase::Error | ChatPhase::AuthRequired => {
                Some(ChatPhase::Starting)
            }
            ChatPhase::Ready => Some(ChatPhase::Prompting),
            _ => None,
        };

        if let Some(next_phase) = next_optimistic_phase {
            if self.transcript.optimistic_previous_phase.is_none() {
                self.transcript.optimistic_previous_phase = Some(current_phase);
            }
            self.transcript.window.slots_mut().phase = next_phase;
        }

        self.stream.clear_deferred_flush(true);
        let update = self.reconcile_rows_and_schedule(false, cx);
        self.apply_list_update(update, false);
        self.viewport.reset_to_tail(&self.list_state);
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
        let before = self.transcript.pending_user_messages.len();
        self.transcript
            .pending_user_messages
            .retain(|item| &item.id != item_id);
        let cleared_status = self.transcript.pending_status_label.take().is_some();

        if self.transcript.pending_user_messages.is_empty() {
            self.transcript.optimistic_turn_started_at_ms = None;
            let current_phase = self.transcript.window.slots().phase;

            if let Some(prev_phase) = self.transcript.optimistic_previous_phase.take()
                && matches!(current_phase, ChatPhase::Starting | ChatPhase::Prompting)
            {
                self.transcript.window.slots_mut().phase = prev_phase;
            } else if current_phase == ChatPhase::Starting {
                self.transcript.window.slots_mut().phase = ChatPhase::Idle;
            }
        }

        self.sync_elapsed_ticker(cx);

        if self.transcript.pending_user_messages.len() != before || cleared_status {
            let update = self.reconcile_rows_and_schedule(false, cx);
            self.apply_list_update(update, false);
            self.rebuild_minimap_turns(cx);
            cx.notify();
        }
    }

    pub(super) fn has_active_subagent_rows(&self) -> bool {
        !self.row_cache.active_subagent_row_indices.is_empty()
    }

    pub(super) fn has_active_subagents(&self) -> bool {
        self.transcript
            .window
            .slots()
            .subagents
            .as_deref()
            .is_some_and(|list| list.iter().any(|item| item.status.is_active()))
            || self.has_active_subagent_rows()
    }

    pub(super) fn should_tick_elapsed(&self) -> bool {
        if !self.stream.window_visible {
            return false;
        }

        let slots = self.transcript.window.slots();

        let active_turn = self.is_turn_active()
            && slots.phase != ChatPhase::AwaitingPermission
            && slots.pending_permissions.is_empty();

        active_turn || self.has_active_subagent_rows()
    }

    pub(super) fn sync_elapsed_ticker(&mut self, cx: &mut Context<Self>) {
        sync_elapsed_ticker(
            self,
            cx,
            |this| &mut this.stream.elapsed_ticker,
            Self::should_tick_elapsed,
        );
    }

    fn rebuild_item_tracking(&mut self) {
        self.transcript.item_versions.clear();
        self.row_cache.user_seq_by_id.clear();
        let start = self.transcript.window.first_seq();
        self.row_cache
            .sync_user_seq_from(self.transcript.window.items(), start, 0);

        let len = self.transcript.window.items().len();
        self.transcript.item_versions.reserve(len);

        for _ in 0..len {
            let ver = self.transcript.alloc_item_version();
            self.transcript.item_versions.push(ver);
        }

        self.row_cache.changed_file_count.set(None);
    }

    fn invalidate_assistant_parse_item(&mut self, item_id: &TranscriptItemId) {
        self.transcript
            .grouper
            .invalidate_assistant_parse_cache(item_id);

        let slot = self
            .stream
            .assistant_parse_slots
            .entry(item_id.clone())
            .or_default();
        slot.item_gen = slot.item_gen.wrapping_add(1);
        slot.in_flight = None;
        slot.pending_followup = None;
        slot.last_applied_version = 0;
    }

    pub(super) fn reconcile_rows_and_schedule(
        &mut self,
        refresh_minimap: bool,
        cx: &mut Context<Self>,
    ) -> GrouperUpdate {
        let mut needed_parses = Vec::new();

        let update = self.reconcile_rows_with_mode(
            None,
            AssistantParseMode::DeferAll,
            Some(&mut needed_parses),
        );

        for item_id in needed_parses {
            self.schedule_assistant_parse(&item_id, false, refresh_minimap, cx);
        }

        update
    }

    pub(super) fn reconcile_rows_with_mode(
        &mut self,
        preparsed: Option<&mut PreparsedTranscriptMarkdown>,
        parse_mode: AssistantParseMode,
        needed_parses: Option<&mut Vec<TranscriptItemId>>,
    ) -> GrouperUpdate {
        self.stream
            .reconcile_count
            .set(self.stream.reconcile_count.get() + 1);
        let fast_tail_only = mem::take(&mut self.stream.tail_streaming_delta_only);

        if fast_tail_only && preparsed.is_none() {
            let fast_update = match self.transcript.window.items().last() {
                Some(TranscriptItem::Thought(thought)) => self
                    .transcript
                    .grouper
                    .try_fast_update_streaming_thought(thought),
                _ => None,
            };

            if let Some(update) = fast_update {
                if !matches!(update, GrouperUpdate::NoChange) {
                    self.row_cache.bump_content_generations();
                }
                return update;
            }
        }

        let pending_status = self.transcript.active_pending_status();
        let is_turn_active = self.transcript.is_turn_active();

        let update = self
            .transcript
            .grouper
            .reconcile_with_versions_and_preparsed_mode(
                self.transcript.window.items(),
                Some(&self.transcript.item_versions),
                preparsed,
                &self.transcript.pending_user_messages,
                pending_status.as_ref(),
                &self.transcript.window.slots().plan,
                self.transcript.window.slots().turn_focus.as_deref(),
                is_turn_active,
                self.transcript.fork_info.as_ref(),
                parse_mode,
                needed_parses,
            );

        if !matches!(update, GrouperUpdate::NoChange) {
            self.row_cache.refresh(&self.transcript.grouper);
        }

        update
    }

    /// Schedules an off-thread incremental or finalization Markdown parse for `item_id`.
    /// Rapid streaming versions coalesce behind a single in-flight background job per item,
    /// while finalization (`streaming == false`) immediately supersedes an obsolete streaming job.
    pub(super) fn schedule_assistant_parse(
        &mut self,
        item_id: &TranscriptItemId,
        count_reconcile: bool,
        refresh_minimap: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((idx, msg)) = find_assistant_item(self.transcript.window.items(), item_id) else {
            return false;
        };
        if msg.text.is_empty() {
            return false;
        }

        let item_version = self.transcript.item_versions[idx];
        let streaming = msg.streaming;
        let epoch = self.stream.assistant_parse_epoch;

        if self
            .transcript
            .grouper
            .assistant_row_has_parsed_state(item_id, item_version, streaming)
        {
            return false;
        }

        let slot = self
            .stream
            .assistant_parse_slots
            .entry(item_id.clone())
            .or_default();
        let item_gen = slot.item_gen;

        if let Some(in_flight) = slot.in_flight
            && in_flight.epoch == epoch
            && in_flight.item_gen == item_gen
        {
            if in_flight.item_version == item_version && in_flight.streaming == streaming {
                return true;
            }

            if in_flight.streaming && streaming {
                let prev = slot.pending_followup;
                slot.pending_followup = Some(PendingAssistantParse {
                    count_reconcile: count_reconcile || prev.is_some_and(|p| p.count_reconcile),
                    refresh_minimap: refresh_minimap || prev.is_some_and(|p| p.refresh_minimap),
                });
                return true;
            }
        }

        let existing_prefix = self.transcript.grouper.stream_prefix_for(item_id);
        let job = AssistantParseJob::prepare(msg, item_version, existing_prefix);

        slot.in_flight = Some(InFlightAssistantParse {
            epoch,
            item_gen,
            item_version,
            streaming,
        });

        slot.pending_followup = None;

        let bg_task = cx.background_spawn(async move { job.run() });

        cx.spawn(async move |this, cx| {
            let parsed = bg_task.await;

            let _ = this.update(cx, |this, cx| {
                this.finish_background_assistant_parse(
                    epoch,
                    item_gen,
                    count_reconcile,
                    refresh_minimap,
                    parsed,
                    cx,
                );
            });
        })
        .detach();

        true
    }

    fn finish_background_assistant_parse(
        &mut self,
        epoch: u64,
        item_gen: u64,
        count_reconcile: bool,
        refresh_minimap: bool,
        parsed: AssistantParsedResult,
        cx: &mut Context<Self>,
    ) {
        if self.stream.assistant_parse_epoch != epoch {
            return;
        }

        let item_id = parsed.item_id.clone();

        let Some(slot) = self.stream.assistant_parse_slots.get_mut(&item_id) else {
            return;
        };
        if slot.item_gen != item_gen {
            return;
        }

        let is_current_in_flight = slot.in_flight.is_some_and(|flight| {
            flight.epoch == epoch
                && flight.item_gen == item_gen
                && flight.item_version == parsed.item_version
                && flight.streaming == parsed.streaming
        });

        if is_current_in_flight {
            slot.in_flight = None;
        }

        let followup = is_current_in_flight
            .then(|| slot.pending_followup.take())
            .flatten();

        if !self.stream.window_visible {
            self.stream.deferred_rows_dirty = true;
            if refresh_minimap {
                self.stream.deferred_minimap_dirty = true;
            }
            return;
        }

        let Some((idx, msg)) = find_assistant_item(self.transcript.window.items(), &item_id) else {
            self.stream.assistant_parse_slots.remove(&item_id);
            return;
        };

        let current_version = self.transcript.item_versions[idx];
        let current_streaming = msg.streaming;
        let current_text_len = msg.text.len();

        let is_stale = if parsed.streaming {
            !current_streaming
                || current_text_len < parsed.text_len
                || parsed.item_version <= slot.last_applied_version
        } else {
            current_streaming || current_version != parsed.item_version
        };

        if !is_stale {
            slot.last_applied_version = parsed.item_version;
            let preview_now_present = parsed.preview_text.is_some();

            if count_reconcile {
                self.stream
                    .reconcile_count
                    .set(self.stream.reconcile_count.get() + 1);
            }

            let update = self
                .transcript
                .grouper
                .apply_background_assistant_parse(msg, parsed);

            let applied_update = if let Some(update) = update {
                if !matches!(update, GrouperUpdate::NoChange) {
                    self.row_cache.bump_content_generations();
                }
                update
            } else {
                // Row did not exist yet; reconcile once to insert it from staged background parses.
                let update =
                    self.reconcile_rows_with_mode(None, AssistantParseMode::DeferAll, None);

                if count_reconcile {
                    self.stream
                        .reconcile_count
                        .set(self.stream.reconcile_count.get().saturating_sub(1));
                }

                update
            };

            self.apply_list_update(applied_update, false);
            self.reconcile_selection_after_rows_changed();
            self.sync_elapsed_ticker(cx);
            self.reconcile_docked_presence(cx);

            let needs_minimap_refresh = refresh_minimap
                || !current_streaming
                || (preview_now_present
                    && self
                        .viewport
                        .minimap_turns
                        .last()
                        .is_some_and(|turn| turn.assistant_preview.is_none()));

            if needs_minimap_refresh && !self.try_update_tail_minimap_preview(cx) {
                self.rebuild_minimap_turns(cx);
            }

            cx.notify();
        }

        if let Some(pending) = followup {
            self.schedule_assistant_parse(
                &item_id,
                pending.count_reconcile,
                pending.refresh_minimap,
                cx,
            );
        } else if is_stale
            && !current_streaming
            && !self.transcript.grouper.assistant_row_has_parsed_state(
                &item_id,
                current_version,
                false,
            )
        {
            self.schedule_assistant_parse(&item_id, false, refresh_minimap, cx);
        }
    }

    /// Replaces the pane's transcript and slot state from a fresh `ChatSnapshot`.
    pub fn apply_snapshot(&mut self, snapshot: ChatSnapshot, cx: &mut Context<Self>) {
        self.apply_snapshot_with_preparsed(snapshot, PreparsedTranscriptMarkdown::default(), cx);
    }

    /// Replaces the pane's transcript and slot state from an immutable `PreparsedChatSnapshot`
    /// without recomputing `ContentDigest` over assistant or subagent text on the UI thread.
    pub fn apply_preparsed_snapshot(
        &mut self,
        prepared: PreparsedChatSnapshot,
        cx: &mut Context<Self>,
    ) {
        let (snapshot, preparsed) = prepared.into_parts();
        self.apply_snapshot_with_preparsed(snapshot, preparsed, cx);
    }

    /// Replaces the pane's transcript and slot state using markdown blocks pre-parsed off the UI
    /// thread so opening or switching chats avoids main-thread markdown parsing bursts.
    pub fn apply_snapshot_with_preparsed(
        &mut self,
        snapshot: ChatSnapshot,
        mut preparsed: PreparsedTranscriptMarkdown,
        cx: &mut Context<Self>,
    ) {
        let prev_phase = self.transcript.window.slots().phase;
        let prev_title = self.transcript.window.slots().title.clone();
        let prev_metrics = self.transcript.window.slots().turn_metrics.clone();

        self.transcript.window.apply_snapshot(snapshot);
        self.rebuild_item_tracking();
        self.viewport.minimap_preview_cache.clear();
        self.find.row_input_cache.clear();
        self.bump_local_media_epoch();
        self.transcript.rebuild_attention_subagents();
        self.transcript.optimistic_previous_phase = None;
        self.row_cache.hovered_message_row = None;
        self.viewport.loading_older_history_epoch = None;

        if !self.disclosures.bg_task_outputs.is_empty() {
            let live_bg_ids: FxHashSet<&BackgroundTaskId> = self
                .transcript
                .window
                .items()
                .iter()
                .filter_map(|item| match item {
                    TranscriptItem::BackgroundTask(task) => Some(&task.task_id),
                    _ => None,
                })
                .collect();

            self.disclosures.bg_task_outputs.retain(|id, state| {
                matches!(state, BackgroundTaskOutputState::Loaded(_)) && live_bg_ids.contains(id)
            });
        }

        self.stream.clear_deferred_flush(true);
        self.stream.assistant_parse_epoch = self.stream.assistant_parse_epoch.wrapping_add(1);
        self.stream.assistant_parse_slots.clear();
        self.transcript.grouper.clear_background_parse_state();
        self.stream.last_stream_reconcile_at = None;
        self.stream.clear_fades();

        for item in self.transcript.window.items() {
            let streaming_id = match item {
                TranscriptItem::AssistantMessage(msg) if msg.streaming => Some(&msg.id),
                TranscriptItem::Thought(thought) if thought.streaming => Some(&thought.id),
                _ => None,
            };

            if let Some(id) = streaming_id {
                self.stream.fade_items.insert(
                    id.clone(),
                    StreamFadeItemState::Streaming {
                        animate_initial: false,
                        last_update_at: None,
                    },
                );
            }
        }

        if !self.transcript.pending_user_messages.is_empty() {
            let recent_texts: Vec<String> = self
                .transcript
                .window
                .items()
                .iter()
                .rev()
                .take(4)
                .filter_map(|item| match item {
                    TranscriptItem::UserMessage(user) => Some(user.text.clone()),
                    _ => None,
                })
                .collect();

            for text in recent_texts {
                self.transcript.clear_acknowledged_pending(&text);
            }
        }

        if !matches!(
            self.transcript.window.slots().phase,
            ChatPhase::Idle | ChatPhase::Starting | ChatPhase::Prompting
        ) {
            self.transcript.pending_status_label = None;
            self.transcript.optimistic_turn_started_at_ms = None;
        }

        let preparsed_opt = (!preparsed.is_empty()).then_some(&mut preparsed);
        let update =
            self.reconcile_rows_with_mode(preparsed_opt, AssistantParseMode::SyncFallback, None);
        self.apply_list_update(update, true);
        self.selection.reset_all();
        self.viewport.reset_to_tail(&self.list_state);
        self.reconcile_docked_presence(cx);
        self.rebuild_minimap_turns(cx);
        self.sync_elapsed_ticker(cx);

        let prev_latest_activity = self.transcript.latest_activity_at_ms;
        let slots = self.transcript.window.slots();

        self.transcript.latest_activity_at_ms =
            derive_last_chat_activity_at_ms(self.transcript.window.items())
                .into_iter()
                .chain(slots.active_turn_started_at_ms)
                .chain(slots.last_model_activity_at_ms)
                .filter(|&ts| ts > 0)
                .max();

        let activity_cleared = prev_latest_activity.is_some()
            && self.transcript.latest_activity_at_ms.is_none()
            && self.transcript.window.total_items() == 0;

        cx.emit(ChatViewEvent::SlotsChanged {
            chat_id: self.chat_id.clone(),
            phase_changed: prev_phase != slots.phase,
            title_changed: prev_title != slots.title,
            composer_slots_changed: true,
            activity_cleared,
        });

        if prev_metrics != slots.turn_metrics {
            cx.emit(ChatViewEvent::MetricsChanged {
                chat_id: self.chat_id.clone(),
                metrics: slots.turn_metrics.clone(),
            });
        }

        cx.notify();
    }

    fn capture_pre_delete_snapshot(&self, patch: &ChatPatch) -> PreDeleteSnapshot {
        let mut splice_count = 0usize;
        let mut single_delete = None;

        for op in &patch.ops {
            if let ViewOp::SpliceItems {
                from_index,
                delete_count,
                ..
            } = op
            {
                splice_count += 1;
                if *delete_count > 0 {
                    single_delete = Some((*from_index, *delete_count));
                }
            }
        }

        let Some((from_index, delete_count)) = single_delete else {
            return PreDeleteSnapshot::None;
        };

        let window = &self.transcript.window;
        let old_total = window.total_items();
        let window_start = window.first_seq();
        let window_end = window.end_seq();

        if splice_count == 1
            && !(old_total > 0 && from_index == 0 && delete_count >= old_total)
            && from_index >= window_start
            && from_index <= window_end
        {
            let local_start = from_index - window_start;
            let local_end = from_index.saturating_add(delete_count).min(window_end) - window_start;
            let items = window.items();

            let mut removed_assistant_ids = SmallVec::new();
            let mut removed_user_ids = SmallVec::new();
            let mut removed_had_tool_diffs = false;
            let mut removed_touched_turn_message = false;

            for item in &items[local_start..local_end] {
                match item {
                    TranscriptItem::AssistantMessage(msg) => {
                        removed_assistant_ids.push(msg.id.clone());
                        removed_touched_turn_message = true;
                    }
                    TranscriptItem::UserMessage(user) => {
                        removed_user_ids.push(user.id.clone());
                        removed_touched_turn_message = true;
                    }
                    _ if item_has_tool_diffs(item) => removed_had_tool_diffs = true,
                    _ => {}
                }
            }

            let had_later_user_row = items[local_end..]
                .iter()
                .any(|item| matches!(item, TranscriptItem::UserMessage(_)));

            return PreDeleteSnapshot::SingleInWindow {
                removed_assistant_ids,
                removed_user_ids,
                removed_had_tool_diffs,
                removed_touched_turn_message,
                had_later_user_row,
            };
        }

        let pre_assistant_ids = window
            .items()
            .iter()
            .filter_map(|item| match item {
                TranscriptItem::AssistantMessage(msg) => Some(msg.id.clone()),
                _ => None,
            })
            .collect();

        PreDeleteSnapshot::Fallback { pre_assistant_ids }
    }

    fn apply_pre_delete_invalidation(
        &mut self,
        pre_delete: PreDeleteSnapshot,
        removed_count: usize,
        inserted_count: usize,
        effects: &mut PatchBatchEffects,
    ) -> (bool, bool) {
        match pre_delete {
            PreDeleteSnapshot::None => (false, false),
            PreDeleteSnapshot::SingleInWindow {
                removed_assistant_ids,
                removed_user_ids,
                removed_had_tool_diffs,
                removed_touched_turn_message,
                had_later_user_row,
            } => {
                if removed_had_tool_diffs {
                    self.row_cache.changed_file_count.set(None);
                }

                for id in removed_assistant_ids {
                    self.invalidate_assistant_parse_item(&id);
                }

                for id in removed_user_ids {
                    self.row_cache.user_seq_by_id.remove(&id);
                }

                effects.minimap_turns_dirty |= removed_touched_turn_message
                    || (removed_count != inserted_count && had_later_user_row);

                (had_later_user_row, false)
            }
            PreDeleteSnapshot::Fallback { pre_assistant_ids } => {
                self.invalidate_absent_assistant_ids(&pre_assistant_ids);
                self.row_cache.changed_file_count.set(None);
                effects.minimap_turns_dirty = true;
                (false, true)
            }
        }
    }

    fn invalidate_absent_assistant_ids(&mut self, pre_assistant_ids: &[TranscriptItemId]) {
        if pre_assistant_ids.is_empty() {
            return;
        }

        let absent_ids: SmallVec<[TranscriptItemId; 4]> = {
            let live_ids: FxHashSet<&TranscriptItemId> = self
                .transcript
                .window
                .items()
                .iter()
                .filter_map(|item| match item {
                    TranscriptItem::AssistantMessage(msg) => Some(&msg.id),
                    _ => None,
                })
                .collect();

            pre_assistant_ids
                .iter()
                .filter(|id| !live_ids.contains(id))
                .cloned()
                .collect()
        };

        for id in absent_ids {
            self.invalidate_assistant_parse_item(&id);
        }
    }

    fn record_inserted_item_effects(
        &mut self,
        idx: usize,
        effects: &mut PatchBatchEffects,
    ) -> (bool, bool) {
        let mut user_arrived = false;
        let mut touched_turn = false;
        let mut ack_user_text = None;
        let mut invalidate_assistant = None;

        {
            let incoming = &self.transcript.window.items()[idx];
            effects.bump_activity(transcript_item_activity_at_ms(incoming));

            if item_has_tool_diffs(incoming) {
                self.row_cache.changed_file_count.set(None);
            }

            match incoming {
                TranscriptItem::TurnStatus(_) => {
                    effects.turn_settled = true;
                    effects.media_may_have_changed = true;
                    self.transcript.pending_status_label = None;
                    self.transcript.optimistic_turn_started_at_ms = None;
                    self.stream
                        .settle_all_fades(effects.fade_now, effects.fade_duration_ms);
                }
                TranscriptItem::UserMessage(user) => {
                    user_arrived = true;
                    touched_turn = true;
                    effects.user_message_arrived = true;
                    ack_user_text = Some(user.text.clone());
                }
                TranscriptItem::AssistantMessage(msg) => {
                    touched_turn = true;
                    self.transcript.pending_status_label = None;
                    invalidate_assistant = Some(msg.id.clone());

                    self.stream.record_fade_for_stream_state(
                        &msg.id,
                        msg.streaming,
                        effects.fade_now,
                        effects.fade_duration_ms,
                    );
                }
                TranscriptItem::Thought(thought) => {
                    self.transcript.pending_status_label = None;

                    self.stream.record_fade_for_stream_state(
                        &thought.id,
                        thought.streaming,
                        effects.fade_now,
                        effects.fade_duration_ms,
                    );
                }
                TranscriptItem::ToolCall(tool) => {
                    self.transcript.pending_status_label = None;

                    if tool.status == ToolCallStatus::Completed
                        && !matches!(
                            tool.tool_type,
                            ToolCallType::Read | ToolCallType::Search | ToolCallType::Think
                        )
                    {
                        effects.media_may_have_changed = true;
                    }
                }
                _ => {}
            }
        }

        if let Some(text) = ack_user_text {
            self.transcript.clear_acknowledged_pending(&text);
        }
        if let Some(id) = invalidate_assistant {
            self.invalidate_assistant_parse_item(&id);
        }

        (user_arrived, touched_turn)
    }

    fn process_inserted_item_range(
        &mut self,
        range: Range<usize>,
        effects: &mut PatchBatchEffects,
    ) -> (bool, bool) {
        let mut user_arrived = false;
        let mut touched_turn = false;

        for idx in range {
            let (item_user, item_turn) = self.record_inserted_item_effects(idx, effects);
            user_arrived |= item_user;
            touched_turn |= item_turn;
        }

        (user_arrived, touched_turn)
    }

    fn consume_reset_all_edit(&mut self, effects: &mut PatchBatchEffects) {
        effects.batch_tail_streaming_only = false;
        effects.summary.items_changed = true;
        effects.items_truncated = true;
        effects.minimap_turns_dirty = true;
        effects.media_may_have_changed = true;

        self.rebuild_item_tracking();
        self.viewport.minimap_preview_cache.clear();
        self.find.row_input_cache.clear();
        self.stream.assistant_parse_epoch = self.stream.assistant_parse_epoch.wrapping_add(1);
        self.stream.assistant_parse_slots.clear();
        self.transcript.grouper.clear_background_parse_state();
        self.stream.clear_fades();

        let mut ack_texts = Vec::new();

        for item in self.transcript.window.items() {
            effects.bump_activity(transcript_item_activity_at_ms(item));

            match item {
                TranscriptItem::TurnStatus(_) => {
                    effects.turn_settled = true;
                    self.transcript.pending_status_label = None;
                    self.transcript.optimistic_turn_started_at_ms = None;
                }
                TranscriptItem::UserMessage(user) => {
                    effects.user_message_arrived = true;
                    if !self.transcript.pending_user_messages.is_empty() {
                        ack_texts.push(user.text.clone());
                    }
                }
                TranscriptItem::AssistantMessage(msg) => {
                    self.transcript.pending_status_label = None;

                    if msg.streaming {
                        self.stream.fade_items.insert(
                            msg.id.clone(),
                            StreamFadeItemState::Streaming {
                                animate_initial: false,
                                last_update_at: None,
                            },
                        );
                    }
                }
                TranscriptItem::Thought(thought) => {
                    self.transcript.pending_status_label = None;

                    if thought.streaming {
                        self.stream.fade_items.insert(
                            thought.id.clone(),
                            StreamFadeItemState::Streaming {
                                animate_initial: false,
                                last_update_at: None,
                            },
                        );
                    }
                }
                TranscriptItem::ToolCall(_) => {
                    self.transcript.pending_status_label = None;
                }
                _ => {}
            }
        }

        for text in ack_texts {
            self.transcript.clear_acknowledged_pending(&text);
        }
    }

    fn consume_changed_slots(
        &mut self,
        changed_slots: &[SlotKind],
        prev_queued: Option<&[String]>,
        effects: &mut PatchBatchEffects,
    ) {
        for &kind in changed_slots {
            match kind {
                SlotKind::Phase => {
                    effects.summary.phase_changed = true;
                    effects.summary.composer_slots_changed = true;
                    let next_phase = self.transcript.window.slots().phase;
                    let is_terminal = matches!(
                        next_phase,
                        ChatPhase::Error | ChatPhase::AuthRequired | ChatPhase::Closed
                    );
                    let is_idle_after_ack =
                        matches!(next_phase, ChatPhase::Idle | ChatPhase::Ready)
                            && self.transcript.pending_user_messages.is_empty();

                    if is_terminal || is_idle_after_ack {
                        self.transcript.pending_status_label = None;
                        self.transcript.optimistic_turn_started_at_ms = None;
                    }
                }
                SlotKind::Title => effects.summary.title_changed = true,
                SlotKind::Plan | SlotKind::TurnFocus => {
                    effects.summary.items_changed = true;
                    effects.summary.composer_slots_changed = true;
                    effects.batch_tail_streaming_only = false;
                }
                SlotKind::PendingPermissions
                | SlotKind::PendingQuestions
                | SlotKind::PendingUrlElicitations => {
                    self.transcript.rebuild_attention_subagents();
                    effects.summary.items_changed = true;
                    effects.summary.composer_slots_changed = true;
                    effects.batch_tail_streaming_only = false;
                }
                SlotKind::TurnMetrics => effects.metrics_changed = true,
                SlotKind::RewindCapabilities => {
                    effects.summary.items_changed = true;
                    effects.batch_tail_streaming_only = false;
                }
                SlotKind::QueuedPrompts => {
                    effects.summary.composer_slots_changed = true;

                    let current = self
                        .transcript
                        .window
                        .slots()
                        .queued_prompts
                        .as_deref()
                        .unwrap_or_default();
                    let next_ids = owned_queued_answer_ids(current);
                    effects.queued_answers_changed |=
                        prev_queued.is_some_and(|prev| prev != next_ids.as_slice());
                }
                SlotKind::ActiveTurnStartedAtMs | SlotKind::CanBackgroundTools => {}
                SlotKind::ConfigOptions
                | SlotKind::Commands
                | SlotKind::Usage
                | SlotKind::ContextComposition
                | SlotKind::SessionStats
                | SlotKind::LastError
                | SlotKind::SupportsImages
                | SlotKind::QueuePausedReason
                | SlotKind::SteeringMode
                | SlotKind::LastModelActivityAtMs
                | SlotKind::Subagents
                | SlotKind::BackgroundTasks
                | SlotKind::LatestPlanArtifact => effects.summary.composer_slots_changed = true,
            }
        }
    }

    fn reconcile_multi_splice_patch(
        &mut self,
        pre_delete: PreDeleteSnapshot,
        effects: &mut PatchBatchEffects,
    ) {
        if let PreDeleteSnapshot::Fallback { pre_assistant_ids } = pre_delete {
            self.invalidate_absent_assistant_ids(&pre_assistant_ids);
        }

        self.row_cache.changed_file_count.set(None);
        self.row_cache.user_seq_by_id.clear();

        self.row_cache.sync_user_seq_from(
            self.transcript.window.items(),
            self.transcript.window.first_seq(),
            0,
        );

        effects.minimap_turns_dirty = true;

        let len = self.transcript.window.items().len();
        self.process_inserted_item_range(0..len, effects);
    }

    fn consume_item_edits(
        &mut self,
        delta: &WindowPatchDelta,
        pre_delete: PreDeleteSnapshot,
        effects: &mut PatchBatchEffects,
    ) {
        if delta
            .item_edits
            .iter()
            .any(|edit| matches!(edit, WindowItemEdit::ResetAll { .. }))
        {
            self.consume_reset_all_edit(effects);
            return;
        }

        let splice_edit_count = delta
            .item_edits
            .iter()
            .filter(|edit| matches!(edit, WindowItemEdit::Splice { .. }))
            .count();

        let mut pre_delete_slot = Some(pre_delete);

        for &edit in &delta.item_edits {
            match edit {
                WindowItemEdit::ResetAll { .. } => unreachable!(),
                WindowItemEdit::ShiftedBefore { delta: shift_delta } => {
                    effects.batch_tail_streaming_only = false;

                    if shift_delta < 0 {
                        effects.items_truncated = true;
                    }

                    for seq in self.row_cache.user_seq_by_id.values_mut() {
                        *seq = seq.saturating_add_signed(shift_delta);
                    }

                    effects.minimap_turns_dirty = true;
                }
                WindowItemEdit::AppendText(local_index) => {
                    effects.summary.items_changed = true;
                    self.transcript.bump_item_version_at(local_index);

                    let items = self.transcript.window.items();
                    let last_idx = items.len().checked_sub(1);

                    if let Some((item_id, text, streaming, is_assistant)) =
                        items.get(local_index).and_then(stream_item_info)
                    {
                        if splice_edit_count == 0 && Some(local_index) == last_idx && streaming {
                            effects.touched_tail_streaming = true;
                        } else {
                            effects.batch_tail_streaming_only = false;
                        }

                        if is_assistant
                            && !text.trim().is_empty()
                            && self
                                .viewport
                                .minimap_turns
                                .last()
                                .is_some_and(|t| t.assistant_preview.is_none())
                        {
                            effects.minimap_turns_dirty = true;
                        }

                        self.stream.mark_item_streaming(
                            item_id,
                            effects.fade_now,
                            effects.fade_duration_ms,
                            true,
                        );
                    } else {
                        effects.batch_tail_streaming_only = false;
                    }
                }
                WindowItemEdit::SetStreaming {
                    local_index,
                    streaming,
                } => {
                    effects.batch_tail_streaming_only = false;
                    effects.summary.items_changed = true;
                    self.transcript.bump_item_version_at(local_index);

                    if let Some((item_id, _, _, is_assistant)) = self
                        .transcript
                        .window
                        .items()
                        .get(local_index)
                        .and_then(stream_item_info)
                    {
                        if is_assistant && !streaming {
                            effects.minimap_turns_dirty = true;
                        }

                        self.stream.record_fade_for_stream_state(
                            item_id,
                            streaming,
                            effects.fade_now,
                            effects.fade_duration_ms,
                        );
                    }
                }
                WindowItemEdit::Splice {
                    local_start,
                    removed_count,
                    inserted_count,
                } => {
                    effects.batch_tail_streaming_only = false;
                    effects.summary.items_changed = true;

                    if removed_count > 0 {
                        effects.items_truncated = true;
                    }

                    let new_versions: Vec<u64> = (0..inserted_count)
                        .map(|_| self.transcript.alloc_item_version())
                        .collect();
                    self.transcript
                        .item_versions
                        .splice(local_start..local_start + removed_count, new_versions);

                    if splice_edit_count == 1 {
                        let pre = pre_delete_slot.take().unwrap_or(PreDeleteSnapshot::None);

                        let (had_later_user_row, force_full_user_sync) = self
                            .apply_pre_delete_invalidation(
                                pre,
                                removed_count,
                                inserted_count,
                                effects,
                            );

                        let inserted_end = local_start + inserted_count;
                        let (user_arrived, inserted_touched_turn) =
                            self.process_inserted_item_range(local_start..inserted_end, effects);
                        effects.minimap_turns_dirty |= inserted_touched_turn;

                        let shifts_later_user = removed_count != inserted_count
                            && (had_later_user_row
                                || self.transcript.window.items()[inserted_end..]
                                    .iter()
                                    .any(|item| matches!(item, TranscriptItem::UserMessage(_))));

                        if force_full_user_sync || delta.epoch_bumped {
                            self.row_cache.user_seq_by_id.clear();

                            self.row_cache.sync_user_seq_from(
                                self.transcript.window.items(),
                                self.transcript.window.first_seq(),
                                0,
                            );

                            effects.minimap_turns_dirty = true;
                        } else if user_arrived || shifts_later_user {
                            self.row_cache.sync_user_seq_from(
                                self.transcript.window.items(),
                                self.transcript.window.first_seq(),
                                local_start,
                            );
                            effects.minimap_turns_dirty |= shifts_later_user;
                        }
                    }
                }
            }
        }

        if splice_edit_count > 1 {
            let pre = pre_delete_slot.take().unwrap_or(PreDeleteSnapshot::None);
            self.reconcile_multi_splice_patch(pre, effects);
        }
    }

    /// Applies a coalesced batch of `ChatPatch` messages in a single frame with at most one `cx.notify()`.
    pub fn apply_patches_batch(
        &mut self,
        patches: &[ChatPatch],
        cx: &mut Context<Self>,
    ) -> PatchApplySummary {
        let fade_now = cx.background_executor().now();
        let fade_duration_ms = self.stream.fade_duration_ms(cx);
        self.stream.prune_expired_fades(fade_now);

        let mut effects = PatchBatchEffects::new(
            !self.stream.deferred_rows_dirty || self.stream.tail_streaming_delta_only,
            fade_now,
            fade_duration_ms,
        );

        for patch in patches {
            let current_rev = self.transcript.window.revision();
            let will_apply = patch.chat_id == self.chat_id
                && patch.to_revision > current_rev
                && patch.from_revision == current_rev;

            let prev_queued = (will_apply
                && patch.ops.iter().any(|op| {
                    matches!(
                        op,
                        ViewOp::ReplaceSlot {
                            slot: ViewSlotPatch::QueuedPrompts(_)
                        }
                    )
                }))
            .then(|| {
                let previous = self
                    .transcript
                    .window
                    .slots()
                    .queued_prompts
                    .as_deref()
                    .unwrap_or_default();

                owned_queued_answer_ids(previous)
            });

            let pre_delete = if will_apply {
                self.capture_pre_delete_snapshot(patch)
            } else {
                PreDeleteSnapshot::None
            };

            let delta = match self.transcript.window.apply_patch(patch) {
                PatchApplyResult::Applied(delta) => delta,
                PatchApplyResult::ChatMismatch | PatchApplyResult::StaleIgnored => continue,
                PatchApplyResult::RevisionGap { .. } => {
                    effects.summary.revision_gap = true;
                    break;
                }
            };

            if delta.epoch_bumped {
                self.viewport.loading_older_history_epoch = None;
            }

            for op in &patch.ops {
                if let ViewOp::ReplaceSlot { slot } = op {
                    match slot {
                        ViewSlotPatch::Phase(_) => {
                            self.transcript.optimistic_previous_phase = None;
                        }
                        ViewSlotPatch::ActiveTurnStartedAtMs(Some(ts))
                        | ViewSlotPatch::LastModelActivityAtMs(Some(ts)) => {
                            effects.bump_activity(*ts);
                        }
                        _ => {}
                    }
                }
            }

            self.consume_changed_slots(&delta.changed_slots, prev_queued.as_deref(), &mut effects);
            self.consume_item_edits(&delta, pre_delete, &mut effects);
        }

        self.finalize_patch_batch(effects, cx)
    }

    fn finalize_patch_batch(
        &mut self,
        effects: PatchBatchEffects,
        cx: &mut Context<Self>,
    ) -> PatchApplySummary {
        let summary = effects.summary;

        if effects.media_may_have_changed {
            self.bump_local_media_epoch();
        }

        let mut activity_at_changed = false;
        let mut activity_cleared = false;

        if effects.items_truncated
            && self.transcript.window.total_items() == 0
            && self.transcript.pending_user_messages.is_empty()
        {
            let slots = self.transcript.window.slots();

            let next_activity = slots
                .active_turn_started_at_ms
                .into_iter()
                .chain(slots.last_model_activity_at_ms)
                .filter(|&ts| ts > 0)
                .max();

            if self.transcript.latest_activity_at_ms != next_activity {
                self.transcript.latest_activity_at_ms = next_activity;
                activity_at_changed = true;
                activity_cleared = next_activity.is_none();
            }
        } else if let Some(ts) = effects.batch_activity_at_ms
            && self
                .transcript
                .latest_activity_at_ms
                .is_none_or(|prev| ts > prev)
        {
            self.transcript.latest_activity_at_ms = Some(ts);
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
                activity_cleared,
            });
        }

        if effects.metrics_changed {
            cx.emit(ChatViewEvent::MetricsChanged {
                chat_id: self.chat_id.clone(),
                metrics: self.transcript.window.slots().turn_metrics.clone(),
            });
        }

        let tail_only_base = effects.batch_tail_streaming_only
            && effects.touched_tail_streaming
            && !summary.phase_changed
            && !effects.turn_settled
            && !effects.user_message_arrived;

        if !self.stream.window_visible {
            if summary.items_changed || summary.phase_changed || effects.queued_answers_changed {
                let tail_only = tail_only_base && !effects.queued_answers_changed;

                self.stream.tail_streaming_delta_only = if self.stream.deferred_rows_dirty {
                    self.stream.tail_streaming_delta_only && tail_only
                } else {
                    tail_only
                };

                self.stream.deferred_rows_dirty = true;
            }

            if effects.minimap_turns_dirty {
                self.stream.deferred_minimap_dirty = true;
            }
            if self.transcript.window.slots().plan.is_empty() || !self.is_turn_active() {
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
            || effects.turn_settled
            || effects.user_message_arrived;

        if needs_row_reconcile {
            self.stream.deferred_rows_dirty = true;
            self.stream.tail_streaming_delta_only = tail_only_base;
        }
        if effects.minimap_turns_dirty {
            self.stream.deferred_minimap_dirty = true;
        }

        if is_urgent {
            self.stream.deferred_flush_task = None;

            if self.stream.has_deferred_updates() {
                self.flush_deferred_stream_updates(cx);
            } else if summary.title_changed || effects.queued_answers_changed {
                cx.notify();
            }
        } else if needs_row_reconcile {
            self.schedule_paced_stream_flush(cx);
        }

        summary
    }

    pub(super) fn reconcile_docked_presence(&mut self, cx: &mut Context<Self>) {
        if self.inline_plan_row_index().is_none() {
            self.set_plan_docked(false, cx);
        }
        if !self.has_active_subagents() {
            self.set_subagents_docked(false, cx);
        }
    }

    pub(super) fn flush_deferred_stream_updates(&mut self, cx: &mut Context<Self>) {
        self.flush_deferred_stream_updates_impl(false, cx);
    }

    pub(super) fn flush_deferred_stream_updates_impl(
        &mut self,
        in_render: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.stream.window_visible {
            return;
        }

        let rows_dirty = self.stream.deferred_rows_dirty;
        let minimap_dirty = self.stream.deferred_minimap_dirty;
        let fast_tail_only = self.stream.tail_streaming_delta_only;
        self.stream.clear_deferred_flush(true);

        if !rows_dirty && !minimap_dirty {
            return;
        }

        self.stream.last_stream_reconcile_at = Some(cx.background_executor().now());

        if rows_dirty && fast_tail_only {
            let tail_version = self.transcript.item_versions.last().copied();

            if let Some(TranscriptItem::AssistantMessage(msg)) =
                self.transcript.window.items().last()
                && self
                    .transcript
                    .grouper
                    .can_fast_update_streaming_assistant(msg, tail_version)
            {
                let item_id = msg.id.clone();
                if self.schedule_assistant_parse(&item_id, true, minimap_dirty, cx) {
                    return;
                }
            }
        }

        if rows_dirty {
            self.stream.tail_streaming_delta_only = fast_tail_only;
            let update = self.reconcile_rows_and_schedule(minimap_dirty, cx);
            self.apply_list_update(update, false);
            self.reconcile_selection_after_rows_changed();
            self.sync_elapsed_ticker(cx);

            if !in_render {
                self.reconcile_docked_presence(cx);
            }
        }

        if minimap_dirty {
            if in_render {
                super::defer_weak_update(&cx.weak_entity(), cx, |this, cx| {
                    this.rebuild_minimap_turns(cx);
                });
            } else {
                self.rebuild_minimap_turns(cx);
            }
        }

        if !in_render {
            cx.notify();
        }
    }

    pub(super) fn schedule_paced_stream_flush(&mut self, cx: &mut Context<Self>) {
        let target_interval = self
            .stream
            .frame_rate_limit
            .frame_interval(self.stream.display_refresh_interval);
        let now = cx.background_executor().now();
        let elapsed = self
            .stream
            .last_stream_reconcile_at
            .map(|last| now.saturating_duration_since(last));

        if elapsed.is_none_or(|delta| delta >= target_interval) {
            self.stream.deferred_flush_task = None;
            self.flush_deferred_stream_updates(cx);
            return;
        }

        let remaining = target_interval.saturating_sub(elapsed.unwrap_or(Duration::ZERO));

        if self.stream.frame_rate_limit == FrameRateLimit::Vsync
            && let Some(window_handle) = self.stream.render_window
        {
            self.schedule_vsync_flush(window_handle, cx);
        } else {
            self.schedule_interval_flush(remaining, cx);
        }
    }

    pub(super) fn schedule_interval_flush(&mut self, remaining: Duration, cx: &mut Context<Self>) {
        if self.stream.deferred_flush_task.is_some() {
            return;
        }

        self.stream.deferred_flush_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(remaining).await;
            let _ = this.update(cx, |this, cx| {
                this.stream.deferred_flush_task = None;
                this.flush_deferred_stream_updates(cx);
            });
        }));
    }

    pub(super) fn schedule_vsync_flush(
        &mut self,
        window_handle: AnyWindowHandle,
        cx: &mut Context<Self>,
    ) {
        if self.stream.pending_vsync_flush {
            return;
        }

        self.stream.pending_vsync_flush = true;
        self.stream.vsync_flush_generation = self.stream.vsync_flush_generation.wrapping_add(1);
        let generation = self.stream.vsync_flush_generation;
        let weak_self = cx.weak_entity();

        let scheduled = window_handle
            .update(cx, |_root, window, _cx| {
                window.on_next_frame(move |_window, cx| {
                    let _ = weak_self.update(cx, |this, cx| {
                        if this.stream.vsync_flush_generation != generation {
                            return;
                        }
                        this.stream.pending_vsync_flush = false;
                        this.flush_deferred_stream_updates(cx);
                    });
                });
            })
            .is_ok();

        if !scheduled {
            self.stream.pending_vsync_flush = false;
            self.flush_deferred_stream_updates(cx);
        }
    }

    /// Prepends an older transcript page while preserving the reader's visual position.
    pub fn prepend_history_page(
        &mut self,
        request: PagePrependRequest,
        cx: &mut Context<Self>,
    ) -> PrependOutcome {
        self.prepend_history_page_with_preparsed(
            request,
            PreparsedTranscriptMarkdown::default(),
            cx,
        )
    }

    /// Prepends an older transcript page from a sealed `PreparsedHistoryPage` batch
    /// without recomputing `ContentDigest` on the UI thread.
    pub fn prepend_preparsed_history_page(
        &mut self,
        page: PreparsedHistoryPage,
        cx: &mut Context<Self>,
    ) -> PrependOutcome {
        let (items, preparsed) = page.prepared.into_parts();

        let request = PagePrependRequest {
            stream: page.stream,
            request_epoch: page.request_epoch,
            expected_before_seq: page.expected_before_seq,
            start_seq: page.start_seq,
            has_more_before: page.has_more_before,
            total_items: page.total_items,
            items,
        };

        self.prepend_history_page_with_preparsed(request, preparsed, cx)
    }

    /// Prepends an older transcript page using markdown blocks pre-parsed off the UI thread,
    /// validating stream identity, epoch, cursor alignment, and contiguity via `TranscriptWindow`.
    pub fn prepend_history_page_with_preparsed(
        &mut self,
        request: PagePrependRequest,
        mut preparsed: PreparsedTranscriptMarkdown,
        cx: &mut Context<Self>,
    ) -> PrependOutcome {
        let request_epoch = request.request_epoch;
        let prev_first_seq = self.transcript.window.first_seq();
        let outcome = self.transcript.window.prepend_page(request);

        let cleared_loading = !matches!(
            outcome,
            PrependOutcome::Rejected(PrependRejectReason::StreamMismatch)
        ) && self.viewport.loading_older_history_epoch == Some(request_epoch);

        if cleared_loading {
            self.viewport.loading_older_history_epoch = None;
        }

        match outcome {
            PrependOutcome::Prepended {
                inserted_count,
                new_first_seq,
            } => {
                preparsed.clamp_trusted_len(inserted_count);

                // Freeze scroll anchor before prepending rows so the viewport never jumps upward.
                self.list_state.freeze_scroll_position();
                let mut prepended_tool_diffs = false;
                let resync_all_user_seqs = prev_first_seq != new_first_seq + inserted_count;

                for (offset, item) in self.transcript.window.items()[..inserted_count]
                    .iter()
                    .enumerate()
                {
                    if let TranscriptItem::UserMessage(user) = item
                        && !resync_all_user_seqs
                    {
                        self.row_cache
                            .user_seq_by_id
                            .insert(user.id.clone(), new_first_seq + offset);
                    } else if item_has_tool_diffs(item) {
                        prepended_tool_diffs = true;
                    }
                }

                let mut merged_versions =
                    Vec::with_capacity(inserted_count + self.transcript.item_versions.len());

                for _ in 0..inserted_count {
                    merged_versions.push(self.transcript.alloc_item_version());
                }

                if resync_all_user_seqs {
                    self.row_cache.user_seq_by_id.clear();
                    self.row_cache.sync_user_seq_from(
                        self.transcript.window.items(),
                        new_first_seq,
                        0,
                    );
                }

                if prepended_tool_diffs {
                    self.row_cache.changed_file_count.set(None);
                }

                merged_versions.append(&mut self.transcript.item_versions);
                self.transcript.item_versions = merged_versions;

                let preparsed_opt = (!preparsed.is_empty()).then_some(&mut preparsed);
                let mut needed_parses = Vec::new();

                let update = self.reconcile_rows_with_mode(
                    preparsed_opt,
                    AssistantParseMode::DeferStreaming,
                    Some(&mut needed_parses),
                );

                for item_id in needed_parses {
                    self.schedule_assistant_parse(&item_id, false, false, cx);
                }

                self.apply_list_update(update, false);
                self.reconcile_selection_after_rows_changed();
                self.rebuild_minimap_turns(cx);
                cx.notify();
            }
            PrependOutcome::ReachedStart => {
                self.rebuild_minimap_turns(cx);
                cx.notify();
            }
            PrependOutcome::Rejected(_) => {
                if cleared_loading {
                    cx.notify();
                }
            }
        }

        outcome
    }

    /// Clears an in-flight older-history loading indicator when its `request_epoch` matches.
    pub fn finish_older_history_load(&mut self, request_epoch: u64, cx: &mut Context<Self>) {
        if self.viewport.loading_older_history_epoch == Some(request_epoch) {
            self.viewport.loading_older_history_epoch = None;
            cx.notify();
        }
    }

    pub fn scroll_to_bottom(&mut self, cx: &mut Context<Self>) {
        self.viewport.pinned_jump_turn = None;
        self.viewport.scrolling_to_bottom = true;
        self.list_state.scroll_to_end_smooth();
        self.viewport.show_scroll_to_bottom = false;
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui::{AppContext as _, Entity, TestAppContext, WindowAppearance};
    use nmd_base::id::{ChatId, SubagentId, TranscriptItemId};
    use nmd_chat_core::{
        PagePrependRequest, PrependOutcome, PrependRejectReason, TranscriptStreamKey,
    };
    use nmd_i18n::{ResolvedLocale, UiLocale};
    use nmd_protocol::chat::{
        AssistantMessageItem, ChatPatch, ChatPhase, ChatSnapshot, TranscriptItem, UserMessageItem,
        ViewCursor, ViewOp, ViewSlots,
    };
    use nmd_protocol::state::ChatWidthPreference;

    use super::{ChatView, PreparsedHistoryPage};
    use crate::grouper::{
        AssistantRow, PreparedRow, PreparsedHistoryItems, preparse_transcript_markdown,
    };
    use crate::markdown::MarkdownBlock;

    fn init_env(cx: &mut TestAppContext) {
        cx.update(|cx| {
            nmd_ui::init(cx, WindowAppearance::Light);
            UiLocale::set(cx, ResolvedLocale::En);
        });
    }

    fn assistant_item(id: &str, text: &str, created_at_ms: u64) -> TranscriptItem {
        TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from(id),
            turn: 1,
            text: text.to_string(),
            images: None,
            async_questions: None,
            streaming: true,
            created_at_ms,
        }))
    }

    fn streaming_snapshot(chat_id: &ChatId, item_id: &str, text: &str) -> ChatSnapshot {
        ChatSnapshot {
            chat_id: chat_id.clone(),
            cursor: ViewCursor {
                revision: 1,
                start_index: 0,
                end_index: 1,
                total_items: 1,
            },
            items: vec![assistant_item(item_id, text, 1_000)],
            slots: ViewSlots {
                phase: ChatPhase::Prompting,
                ..Default::default()
            },
        }
    }

    fn patch_ops(chat_id: &ChatId, from: u64, to: u64, ops: Vec<ViewOp>) -> ChatPatch {
        ChatPatch {
            chat_id: chat_id.clone(),
            from_revision: from,
            to_revision: to,
            ops,
        }
    }

    fn append_op(id: &str, delta: &str) -> ViewOp {
        ViewOp::AppendText {
            item_id: TranscriptItemId::from(id),
            delta: delta.to_string(),
        }
    }

    fn streaming_op(id: &str, streaming: bool) -> ViewOp {
        ViewOp::SetStreaming {
            item_id: TranscriptItemId::from(id),
            streaming,
        }
    }

    fn splice_replace(item: TranscriptItem) -> ViewOp {
        ViewOp::SpliceItems {
            from_index: 0,
            delete_count: 1,
            items: vec![item],
        }
    }

    fn first_assistant(view: &ChatView) -> &AssistantRow {
        let PreparedRow::AssistantMarkdown(row) = view.transcript.grouper.rows()[0].as_ref() else {
            panic!("expected assistant row");
        };
        row
    }

    fn mount_streaming_view(
        cx: &mut TestAppContext,
        chat_id: &ChatId,
        text: &str,
        preparse: bool,
    ) -> Entity<ChatView> {
        let snapshot = streaming_snapshot(chat_id, "a1", text);
        let preparsed = preparse.then(|| preparse_transcript_markdown(&snapshot.items));

        cx.new(|cx| {
            let mut view = ChatView::new(
                chat_id.clone(),
                "Test",
                ChatWidthPreference::Comfortable,
                cx,
            );

            if let Some(pre) = preparsed {
                view.apply_snapshot_with_preparsed(snapshot, pre, cx);
            } else {
                view.apply_snapshot(snapshot, cx);
            }

            view
        })
    }

    fn advance_ms(cx: &mut TestAppContext, ms: u64) {
        cx.background_executor
            .advance_clock(Duration::from_millis(ms));
    }

    #[gpui::test]
    async fn streaming_deltas_parse_off_thread_and_finalize_footnotes(cx: &mut TestAppContext) {
        init_env(cx);
        let chat_id = ChatId::from("chat-bg-stream");
        let view = mount_streaming_view(cx, &chat_id, "See note[^1].\n\nInitial tail", true);

        // Streaming append schedules background parse without updating blocks synchronously.
        view.update(cx, |view, cx| {
            let patch = patch_ops(
                &chat_id,
                1,
                2,
                vec![append_op("a1", "\n\n```rust\nfn stream_chunk() {}\n")],
            );
            view.apply_patches_batch(&[patch], cx);

            assert!(
                !first_assistant(view)
                    .blocks
                    .iter()
                    .any(|b| matches!(b.as_ref(), MarkdownBlock::CodeBlock { .. })),
                "streaming append must not parse new blocks synchronously on UI thread"
            );
        });

        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            assert!(
                first_assistant(view)
                    .blocks
                    .iter()
                    .any(|b| matches!(b.as_ref(), MarkdownBlock::CodeBlock { .. })),
                "background streaming parse should populate code block once settled"
            );
        });

        // Finalizing with a footnote definition keeps previous blocks until background parse ends.
        advance_ms(cx, 20);

        view.update(cx, |view, cx| {
            let patch = patch_ops(
                &chat_id,
                2,
                3,
                vec![
                    append_op("a1", "```\n\n[^1]: Resolved off-thread."),
                    streaming_op("a1", false),
                ],
            );
            view.apply_patches_batch(&[patch], cx);

            let row = first_assistant(view);
            assert!(!row.blocks.is_empty(), "placeholder should preserve blocks");
            assert!(
                !row.blocks
                    .iter()
                    .any(|b| matches!(b.as_ref(), MarkdownBlock::Footnotes(_))),
                "finalization must not reparse footnotes synchronously on UI thread"
            );
        });

        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            let row = first_assistant(view);
            assert!(!row.streaming);
            assert!(
                row.blocks.iter().any(|b| matches!(
                    b.as_ref(),
                    MarkdownBlock::Footnotes(items) if !items.is_empty()
                )),
                "background finalization should resolve footnote definition"
            );
        });
    }

    #[gpui::test]
    async fn stale_streaming_parses_drop_on_finalization_replacement_and_snapshot(
        cx: &mut TestAppContext,
    ) {
        init_env(cx);
        let chat_id = ChatId::from("chat-bg-stale");
        let view = mount_streaming_view(cx, &chat_id, "Alpha", false);

        // 1. Streaming parse superseded immediately by SetStreaming(false) must not overwrite.
        view.update(cx, |view, cx| {
            view.apply_patches_batch(
                &[patch_ops(
                    &chat_id,
                    1,
                    2,
                    vec![append_op("a1", " streaming-part")],
                )],
                cx,
            );

            view.apply_patches_batch(
                &[patch_ops(
                    &chat_id,
                    2,
                    3,
                    vec![append_op("a1", " final-part"), streaming_op("a1", false)],
                )],
                cx,
            );
        });

        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            let row = first_assistant(view);
            assert!(!row.streaming);
            assert_eq!(
                row.preview_text.as_deref(),
                Some("Alpha streaming-part final-part")
            );
        });

        // 2. Replacing an assistant message with the same ID discards older in-flight parse.
        advance_ms(cx, 20);

        view.update(cx, |view, cx| {
            for (from, to, text, ts) in [
                (3, 4, "Replaced first", 2_000),
                (4, 5, "Replaced second", 2_100),
            ] {
                let op = splice_replace(assistant_item("a1", text, ts));
                view.apply_patches_batch(&[patch_ops(&chat_id, from, to, vec![op])], cx);
            }
        });

        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            assert_ne!(
                first_assistant(view).preview_text.as_deref(),
                Some("Replaced first"),
                "stale background parse from superseded replacement must be discarded"
            );
        });

        advance_ms(cx, 20);
        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            assert_eq!(
                first_assistant(view).preview_text.as_deref(),
                Some("Replaced second")
            );
        });

        // 3. Switching/reloading snapshot drops any in-flight parse from the prior epoch.
        advance_ms(cx, 20);

        view.update(cx, |view, cx| {
            view.apply_patches_batch(
                &[patch_ops(
                    &chat_id,
                    5,
                    6,
                    vec![append_op("a1", " stale-before-switch")],
                )],
                cx,
            );

            view.apply_snapshot(streaming_snapshot(&chat_id, "a1", "Fresh snapshot"), cx);
        });

        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            assert_eq!(
                first_assistant(view).preview_text.as_deref(),
                Some("Fresh snapshot")
            );
        });
    }

    fn user_item(id: &str, turn: u32, text: &str, created_at_ms: u64) -> TranscriptItem {
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from(id),
            turn,
            text: text.to_string(),
            attachments: Vec::new(),
            references: None,
            async_question_replies: None,
            created_at_ms,
        }))
    }

    fn settled_assistant_item(
        id: &str,
        turn: u32,
        text: &str,
        created_at_ms: u64,
    ) -> TranscriptItem {
        TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from(id),
            turn,
            text: text.to_string(),
            images: None,
            async_questions: None,
            streaming: false,
            created_at_ms,
        }))
    }

    #[gpui::test]
    async fn replace_all_items_on_partial_window_succeeds_and_overlapping_gap_rejects(
        cx: &mut TestAppContext,
    ) {
        init_env(cx);
        let chat_id = ChatId::from("chat-partial-replace");

        let partial = ChatSnapshot {
            chat_id: chat_id.clone(),
            cursor: ViewCursor {
                revision: 2,
                start_index: 8,
                end_index: 10,
                total_items: 10,
            },
            items: vec![
                user_item("u8", 4, "Older tail user", 4_000),
                settled_assistant_item("a9", 4, "Older tail reply", 4_100),
            ],
            slots: ViewSlots {
                phase: ChatPhase::Ready,
                ..Default::default()
            },
        };

        let view = cx.new(|cx| {
            let mut view = ChatView::new(
                chat_id.clone(),
                "Test",
                ChatWidthPreference::Comfortable,
                cx,
            );
            view.apply_snapshot(partial, cx);

            view
        });

        let epoch_before = view.read_with(cx, |v, _| v.window_epoch());

        // Overlapping revision gap (from_revision < current && to_revision > current) is rejected.
        view.update(cx, |view, cx| {
            let overlapping_gap = patch_ops(
                &chat_id,
                1,
                3,
                vec![ViewOp::SpliceItems {
                    from_index: 10,
                    delete_count: 0,
                    items: vec![user_item("u-gap", 5, "Should not apply", 5_000)],
                }],
            );
            let summary = view.apply_patches_batch(&[overlapping_gap], cx);

            assert!(summary.revision_gap);
            assert!(!summary.items_changed);
            assert_eq!(view.items().len(), 2);
            assert_eq!(view.cursor().revision, 2);
        });

        // Full replacement on a partial window (start_index > 0) resets the window and bumps epoch.
        view.update(cx, |view, cx| {
            view.viewport.loading_older_history_epoch = Some(epoch_before);

            let replace_all = patch_ops(
                &chat_id,
                2,
                3,
                vec![ViewOp::SpliceItems {
                    from_index: 0,
                    delete_count: 10,
                    items: vec![settled_assistant_item(
                        "a-fresh",
                        1,
                        "Fresh replacement",
                        6_000,
                    )],
                }],
            );
            let summary = view.apply_patches_batch(&[replace_all], cx);

            assert!(summary.items_changed);
            assert!(!summary.revision_gap);
            assert_eq!(view.cursor().start_index, 0);
            assert_eq!(view.cursor().end_index, 1);
            assert_eq!(view.cursor().total_items, 1);
            assert_eq!(view.items().len(), 1);
            assert_eq!(view.items()[0].id().as_str(), "a-fresh");
            assert_eq!(view.transcript.item_versions.len(), 1);
            assert!(view.window_epoch() > epoch_before);
            assert!(!view.is_loading_older_history());
        });

        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            assert_eq!(
                first_assistant(view).preview_text.as_deref(),
                Some("Fresh replacement")
            );
        });
    }

    #[gpui::test]
    async fn stale_epoch_and_cross_stream_prepends_reject_without_clearing_newer_load(
        cx: &mut TestAppContext,
    ) {
        init_env(cx);
        let chat_id = ChatId::from("chat-stale-prepend");
        let sub_a = SubagentId::from("sub-a");
        let sub_b = SubagentId::from("sub-b");

        let partial = ChatSnapshot {
            chat_id: chat_id.clone(),
            cursor: ViewCursor {
                revision: 1,
                start_index: 4,
                end_index: 6,
                total_items: 6,
            },
            items: vec![
                user_item("u4", 2, "Prompt 4", 2_000),
                settled_assistant_item("a5", 2, "Reply 5", 2_100),
            ],
            slots: ViewSlots {
                phase: ChatPhase::Ready,
                ..Default::default()
            },
        };

        let view = cx.new(|cx| {
            let mut view = ChatView::new_for_subagent(
                chat_id.clone(),
                sub_a.clone(),
                "Test",
                ChatWidthPreference::Comfortable,
                cx,
            );
            view.apply_snapshot(partial.clone(), cx);

            view
        });

        let stale_epoch = view.read_with(cx, |v, _| v.window_epoch());

        view.update(cx, |view, cx| {
            view.apply_snapshot(partial, cx);
            let active_epoch = view.window_epoch();
            assert!(active_epoch > stale_epoch);
            view.viewport.loading_older_history_epoch = Some(active_epoch);

            // Stale epoch prepend must be rejected without mutating items or clearing active load.
            let stale_outcome = view.prepend_history_page(
                PagePrependRequest {
                    stream: TranscriptStreamKey::Subagent {
                        chat_id: chat_id.clone(),
                        subagent_id: sub_a.clone(),
                    },
                    request_epoch: stale_epoch,
                    expected_before_seq: 4,
                    start_seq: 2,
                    has_more_before: true,
                    total_items: 6,
                    items: vec![
                        user_item("u2", 1, "Stale 2", 1_000),
                        settled_assistant_item("a3", 1, "Stale 3", 1_100),
                    ],
                },
                cx,
            );

            assert_eq!(
                stale_outcome,
                PrependOutcome::Rejected(PrependRejectReason::StaleEpoch)
            );
            assert_eq!(view.items().len(), 2);
            assert_eq!(view.cursor().start_index, 4);
            assert!(view.is_loading_older_history());

            // Stale failure cleanup must not clear a newer active load.
            view.finish_older_history_load(stale_epoch, cx);
            assert!(view.is_loading_older_history());

            // Cross-subagent prepend with the same epoch must also reject without clearing load.
            let mismatch_outcome = view.prepend_history_page(
                PagePrependRequest {
                    stream: TranscriptStreamKey::Subagent {
                        chat_id: chat_id.clone(),
                        subagent_id: sub_b.clone(),
                    },
                    request_epoch: active_epoch,
                    expected_before_seq: 4,
                    start_seq: 2,
                    has_more_before: true,
                    total_items: 6,
                    items: vec![
                        user_item("other-2", 1, "Other sub", 1_000),
                        settled_assistant_item("other-3", 1, "Other reply", 1_100),
                    ],
                },
                cx,
            );

            assert_eq!(
                mismatch_outcome,
                PrependOutcome::Rejected(PrependRejectReason::StreamMismatch)
            );
            assert_eq!(view.items().len(), 2);
            assert!(view.is_loading_older_history());

            // Matching epoch failure cleanup clears the indicator.
            view.finish_older_history_load(active_epoch, cx);
            assert!(!view.is_loading_older_history());
        });
    }

    #[gpui::test]
    async fn overlapping_page_prepend_trims_duplicates_updates_end_index_and_shifts_before(
        cx: &mut TestAppContext,
    ) {
        init_env(cx);
        let chat_id = ChatId::from("chat-overlap-prepend");

        let partial = ChatSnapshot {
            chat_id: chat_id.clone(),
            cursor: ViewCursor {
                revision: 1,
                start_index: 3,
                end_index: 5,
                total_items: 5,
            },
            items: vec![
                user_item("u3", 2, "User 3", 2_000),
                settled_assistant_item("a4", 2, "Live updated text", 2_100),
            ],
            slots: ViewSlots {
                phase: ChatPhase::Ready,
                ..Default::default()
            },
        };

        let view = cx.new(|cx| {
            let mut view = ChatView::new(
                chat_id.clone(),
                "Test",
                ChatWidthPreference::Comfortable,
                cx,
            );
            view.apply_snapshot(partial, cx);

            view
        });

        view.update(cx, |view, cx| {
            let epoch = view.window_epoch();
            view.viewport.loading_older_history_epoch = Some(epoch);

            // Page covers seq 1..5, overlapping existing seq 3..5.
            let prepared = PreparsedHistoryItems::new(vec![
                user_item("u1", 1, "User 1", 1_000),
                settled_assistant_item("a2", 1, "Reply 2", 1_100),
                user_item("u3", 2, "Stale user 3", 2_000),
                settled_assistant_item("a4", 2, "Stale SQLite text", 2_100),
            ]);

            let outcome = view.prepend_preparsed_history_page(
                PreparsedHistoryPage {
                    stream: TranscriptStreamKey::Main(chat_id.clone()),
                    request_epoch: epoch,
                    expected_before_seq: 3,
                    start_seq: 1,
                    has_more_before: true,
                    total_items: 5,
                    prepared,
                },
                cx,
            );

            assert_eq!(
                outcome,
                PrependOutcome::Prepended {
                    inserted_count: 2,
                    new_first_seq: 1,
                }
            );
            assert!(!view.is_loading_older_history());

            let ids: Vec<&str> = view.items().iter().map(|i| i.id().as_str()).collect();
            assert_eq!(ids, vec!["u1", "a2", "u3", "a4"]);
            assert_eq!(view.transcript.item_versions.len(), 4);
            assert_eq!(
                view.cursor(),
                ViewCursor {
                    revision: 1,
                    start_index: 1,
                    end_index: 5,
                    total_items: 5,
                }
            );

            assert_eq!(
                view.row_cache
                    .user_seq_by_id
                    .get(&TranscriptItemId::from("u1")),
                Some(&1)
            );
            assert_eq!(
                view.row_cache
                    .user_seq_by_id
                    .get(&TranscriptItemId::from("u3")),
                Some(&3)
            );

            match &view.items()[3] {
                TranscriptItem::AssistantMessage(msg) => {
                    assert_eq!(msg.text, "Live updated text");
                }
                other => panic!("expected assistant item, got {other:?}"),
            }

            // Splice strictly before window start shifts first_seq and user_seq_by_id.
            let shift_patch = patch_ops(
                &chat_id,
                1,
                2,
                vec![ViewOp::SpliceItems {
                    from_index: 0,
                    delete_count: 1,
                    items: Vec::new(),
                }],
            );
            let summary = view.apply_patches_batch(&[shift_patch], cx);

            assert!(!summary.revision_gap);
            assert_eq!(view.cursor().start_index, 0);
            assert_eq!(view.cursor().end_index, 4);
            assert_eq!(view.cursor().total_items, 4);
            assert_eq!(
                view.row_cache
                    .user_seq_by_id
                    .get(&TranscriptItemId::from("u1")),
                Some(&0)
            );
            assert_eq!(
                view.row_cache
                    .user_seq_by_id
                    .get(&TranscriptItemId::from("u3")),
                Some(&2)
            );
        });
    }
}
