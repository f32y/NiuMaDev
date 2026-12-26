//! Snapshot/patch ingestion, streaming frame pacing, optimistic turns, minimap sync, and caches.

use std::mem;
use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

use gpui::{AnyWindowHandle, AppContext, Context, SharedString};
use nmd_base::id::{BackgroundTaskId, TranscriptItemId};
use nmd_chat_core::truncate_preview_text;
use nmd_protocol::chat::{
    AssistantMessageItem, BlobRef, ChatPatch, ChatPhase, ChatSnapshot, ChatTurnMetrics,
    FileReference, QueuedPromptItem, ToolCallStatus, ToolCallType, TranscriptItem, UserMessageItem,
    ViewOp, ViewSlotPatch, derive_last_chat_activity_at_ms, transcript_item_activity_at_ms,
};
use nmd_protocol::state::{ChatWidthPreference, FrameRateLimit};
use rustc_hash::FxHashSet;
use smallvec::SmallVec;

use super::{
    ChatView, ChatViewEvent, InFlightAssistantParse, MessageActionTarget, PatchApplySummary,
    PendingAssistantParse, now_ms,
};
use crate::background_task_card::BackgroundTaskOutputState;
use crate::grouper::{
    AssistantParseJob, AssistantParseMode, AssistantParsedResult, GrouperUpdate, PreparedRow,
    PreparsedChatSnapshot, PreparsedHistoryItems, PreparsedTranscriptMarkdown,
};
use crate::minimap::{derive_loaded_minimap_turns_cached, merge_outline_with_loaded_turns};
use crate::stream_fade::StreamFadeItemState;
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
            self.transcript.cursor.start_index,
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
        self.transcript.slots.turn_metrics.as_ref()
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
        let truncated = truncate_preview_text(preview, 120);
        (!truncated.is_empty()).then(|| SharedString::from(truncated))
    }

    /// Joins and copies all assistant reply text belonging to `turn`, offloading large
    /// (>64-line or >16 KiB) merges to the background executor so footer clicks stay responsive.
    pub(super) fn copy_turn_replies(&mut self, turn: u32, cx: &mut Context<Self>) {
        const SYNC_COPY_MAX_LINES: usize = 64;
        const SYNC_COPY_MAX_BYTES: usize = 16 * 1024;

        let parts: Vec<&str> = self
            .transcript
            .items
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
            .items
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
            .items
            .last()
            .map_or(1, |item| item.turn().saturating_add(1));

        self.transcript.pending_user_messages.push(UserMessageItem {
            id: id.clone(),
            turn: next_turn,
            text,
            attachments,
            references: (!references.is_empty()).then_some(references),
            created_at_ms: created_at,
        });

        self.transcript.pending_status_label = status_label;
        self.transcript.optimistic_turn_started_at_ms = Some(created_at);

        let next_optimistic_phase = match self.transcript.slots.phase {
            ChatPhase::Idle | ChatPhase::Error | ChatPhase::AuthRequired => {
                Some(ChatPhase::Starting)
            }
            ChatPhase::Ready => Some(ChatPhase::Prompting),
            _ => None,
        };

        if let Some(next_phase) = next_optimistic_phase {
            if self.transcript.optimistic_previous_phase.is_none() {
                self.transcript.optimistic_previous_phase = Some(self.transcript.slots.phase);
            }
            self.transcript.slots.phase = next_phase;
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

            if let Some(prev_phase) = self.transcript.optimistic_previous_phase.take()
                && matches!(
                    self.transcript.slots.phase,
                    ChatPhase::Starting | ChatPhase::Prompting
                )
            {
                self.transcript.slots.phase = prev_phase;
            } else if self.transcript.slots.phase == ChatPhase::Starting {
                self.transcript.slots.phase = ChatPhase::Idle;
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
            .slots
            .subagents
            .as_deref()
            .is_some_and(|list| list.iter().any(|item| item.status.is_active()))
            || self.has_active_subagent_rows()
    }

    pub(super) fn should_tick_elapsed(&self) -> bool {
        if !self.stream.window_visible {
            return false;
        }

        let active_turn = self.is_turn_active()
            && self.transcript.slots.phase != ChatPhase::AwaitingPermission
            && self.transcript.slots.pending_permissions.is_empty();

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
        let start = self.transcript.cursor.start_index;
        self.row_cache
            .sync_user_seq_from(&self.transcript.items, start, 0);

        let len = self.transcript.items.len();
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

    fn invalidate_removed_item_range(&mut self, range: Range<usize>) {
        let mut assistant_ids = Vec::new();
        let mut user_ids = Vec::new();
        let mut had_tool_diffs = false;

        for item in &self.transcript.items[range] {
            match item {
                TranscriptItem::AssistantMessage(msg) => assistant_ids.push(msg.id.clone()),
                TranscriptItem::UserMessage(user) => user_ids.push(user.id.clone()),
                _ if item_has_tool_diffs(item) => had_tool_diffs = true,
                _ => {}
            }
        }

        if had_tool_diffs {
            self.row_cache.changed_file_count.set(None);
        }

        for id in assistant_ids {
            self.invalidate_assistant_parse_item(&id);
        }

        for id in user_ids {
            self.row_cache.user_seq_by_id.remove(&id);
        }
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
            let fast_update = match self.transcript.items.last() {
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
                &self.transcript.items,
                Some(&self.transcript.item_versions),
                preparsed,
                &self.transcript.pending_user_messages,
                pending_status.as_ref(),
                &self.transcript.slots.plan,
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
        let Some((idx, msg)) = find_assistant_item(&self.transcript.items, item_id) else {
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

        let Some((idx, msg)) = find_assistant_item(&self.transcript.items, &item_id) else {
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
        let prev_phase = self.transcript.slots.phase;
        let prev_title = self.transcript.slots.title.clone();
        let prev_metrics = self.transcript.slots.turn_metrics.clone();

        self.transcript.cursor = snapshot.cursor;
        self.transcript.items = snapshot.items;
        self.transcript.slots = snapshot.slots;
        self.rebuild_item_tracking();
        self.viewport.minimap_preview_cache.clear();
        self.find.row_input_cache.clear();
        self.bump_local_media_epoch();
        self.transcript.rebuild_attention_subagents();
        self.transcript.optimistic_previous_phase = None;
        self.row_cache.hovered_message_row = None;
        self.viewport.loading_older_history = false;

        if !self.disclosures.bg_task_outputs.is_empty() {
            let live_bg_ids: FxHashSet<&BackgroundTaskId> = self
                .transcript
                .items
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

        for item in &self.transcript.items {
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
                self.transcript.clear_acknowledged_pending(&text);
            }
        }

        if !matches!(
            self.transcript.slots.phase,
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

        self.transcript.latest_activity_at_ms =
            derive_last_chat_activity_at_ms(&self.transcript.items)
                .into_iter()
                .chain(self.transcript.slots.active_turn_started_at_ms)
                .chain(self.transcript.slots.last_model_activity_at_ms)
                .filter(|&ts| ts > 0)
                .max();

        let activity_cleared = prev_latest_activity.is_some()
            && self.transcript.latest_activity_at_ms.is_none()
            && self.transcript.cursor.total_items == 0;

        cx.emit(ChatViewEvent::SlotsChanged {
            chat_id: self.chat_id.clone(),
            phase_changed: prev_phase != self.transcript.slots.phase,
            title_changed: prev_title != self.transcript.slots.title,
            composer_slots_changed: true,
            activity_cleared,
        });

        if prev_metrics != self.transcript.slots.turn_metrics {
            cx.emit(ChatViewEvent::MetricsChanged {
                chat_id: self.chat_id.clone(),
                metrics: self.transcript.slots.turn_metrics.clone(),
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
        let mut media_may_have_changed = false;
        let mut user_message_arrived = false;
        let mut metrics_changed = false;
        let mut queued_answers_changed = false;
        let mut minimap_turns_dirty = false;
        let mut items_truncated = false;
        let mut batch_activity_at_ms: Option<u64> = None;

        let mut bump_activity = |ts: u64| {
            if ts > 0 {
                batch_activity_at_ms = Some(batch_activity_at_ms.map_or(ts, |prev| prev.max(ts)));
            }
        };

        let mut batch_tail_streaming_only =
            !self.stream.deferred_rows_dirty || self.stream.tail_streaming_delta_only;
        let mut touched_tail_streaming = false;
        let fade_now = cx.background_executor().now();
        let fade_duration_ms = self.stream.fade_duration_ms(cx);
        self.stream.prune_expired_fades(fade_now);

        for patch in patches {
            if patch.chat_id != self.chat_id || patch.to_revision <= self.transcript.cursor.revision
            {
                continue;
            }
            if patch.from_revision > self.transcript.cursor.revision {
                summary.revision_gap = true;
                break;
            }

            for op in &patch.ops {
                match op {
                    ViewOp::AppendText { item_id, delta } => {
                        let last_idx = self.transcript.items.len().checked_sub(1);
                        let mut mutated_idx = None;

                        if let Some((idx, item)) = self.transcript.find_item_mut(item_id) {
                            if let Some((text, streaming, is_assistant)) = stream_fields_mut(item) {
                                text.push_str(delta);
                                summary.items_changed = true;
                                mutated_idx = Some(idx);

                                if Some(idx) == last_idx && *streaming {
                                    touched_tail_streaming = true;
                                } else {
                                    batch_tail_streaming_only = false;
                                }

                                if is_assistant
                                    && self
                                        .viewport
                                        .minimap_turns
                                        .last()
                                        .is_some_and(|t| t.assistant_preview.is_none())
                                    && !delta.trim().is_empty()
                                {
                                    minimap_turns_dirty = true;
                                }
                            } else {
                                batch_tail_streaming_only = false;
                            }
                        }

                        if let Some(idx) = mutated_idx {
                            self.transcript.bump_item_version_at(idx);

                            self.stream.mark_item_streaming(
                                item_id,
                                fade_now,
                                fade_duration_ms,
                                true,
                            );
                        }
                    }
                    ViewOp::SetStreaming { item_id, streaming } => {
                        batch_tail_streaming_only = false;
                        let mut mutated_idx = None;

                        if let Some((idx, item)) = self.transcript.find_item_mut(item_id)
                            && let Some((_, flag, is_assistant)) = stream_fields_mut(item)
                            && *flag != *streaming
                        {
                            *flag = *streaming;
                            summary.items_changed = true;
                            mutated_idx = Some(idx);
                            if is_assistant && !*streaming {
                                minimap_turns_dirty = true;
                            }
                        }

                        if let Some(idx) = mutated_idx {
                            self.transcript.bump_item_version_at(idx);

                            self.stream.record_fade_for_stream_state(
                                item_id,
                                *streaming,
                                fade_now,
                                fade_duration_ms,
                            );
                        }
                    }
                    ViewOp::SpliceItems {
                        from_index,
                        delete_count,
                        items,
                    } => {
                        batch_tail_streaming_only = false;

                        if *delete_count > 0 {
                            items_truncated = true;
                        }

                        if *from_index >= self.transcript.cursor.start_index {
                            let local_start = (*from_index - self.transcript.cursor.start_index)
                                .min(self.transcript.items.len());
                            let local_end =
                                (local_start + *delete_count).min(self.transcript.items.len());

                            let touches_turn_message = self.transcript.items
                                [local_start..local_end]
                                .iter()
                                .chain(items.iter())
                                .any(|item| {
                                    matches!(
                                        item,
                                        TranscriptItem::UserMessage(_)
                                            | TranscriptItem::AssistantMessage(_)
                                    )
                                });

                            let shifts_later_user_row = self.transcript.items[local_end..]
                                .iter()
                                .any(|item| matches!(item, TranscriptItem::UserMessage(_)));

                            self.invalidate_removed_item_range(local_start..local_end);

                            for incoming in items {
                                bump_activity(transcript_item_activity_at_ms(incoming));

                                if item_has_tool_diffs(incoming) {
                                    self.row_cache.changed_file_count.set(None);
                                }

                                match incoming {
                                    TranscriptItem::TurnStatus(_) => {
                                        turn_settled = true;
                                        media_may_have_changed = true;
                                        self.transcript.pending_status_label = None;
                                        self.transcript.optimistic_turn_started_at_ms = None;
                                        self.stream.settle_all_fades(fade_now, fade_duration_ms);
                                    }
                                    TranscriptItem::UserMessage(user) => {
                                        user_message_arrived = true;
                                        self.transcript.clear_acknowledged_pending(&user.text);
                                    }
                                    TranscriptItem::AssistantMessage(msg) => {
                                        self.transcript.pending_status_label = None;
                                        self.invalidate_assistant_parse_item(&msg.id);

                                        self.stream.record_fade_for_stream_state(
                                            &msg.id,
                                            msg.streaming,
                                            fade_now,
                                            fade_duration_ms,
                                        );
                                    }
                                    TranscriptItem::Thought(thought) => {
                                        self.transcript.pending_status_label = None;

                                        self.stream.record_fade_for_stream_state(
                                            &thought.id,
                                            thought.streaming,
                                            fade_now,
                                            fade_duration_ms,
                                        );
                                    }
                                    TranscriptItem::ToolCall(tool) => {
                                        self.transcript.pending_status_label = None;

                                        if tool.status == ToolCallStatus::Completed
                                            && !matches!(
                                                tool.tool_type,
                                                ToolCallType::Read
                                                    | ToolCallType::Search
                                                    | ToolCallType::Think
                                            )
                                        {
                                            media_may_have_changed = true;
                                        }
                                    }
                                    _ => {}
                                }
                            }

                            let new_versions: Vec<u64> = (0..items.len())
                                .map(|_| self.transcript.alloc_item_version())
                                .collect();
                            let len_changed = (local_end - local_start) != items.len();

                            self.transcript
                                .items
                                .splice(local_start..local_end, items.iter().cloned());

                            if user_message_arrived || (len_changed && shifts_later_user_row) {
                                self.row_cache.sync_user_seq_from(
                                    &self.transcript.items,
                                    self.transcript.cursor.start_index,
                                    local_start,
                                );
                            }

                            self.transcript
                                .item_versions
                                .splice(local_start..local_end, new_versions);
                            self.transcript.sync_cursor_end();
                            summary.items_changed = true;
                            minimap_turns_dirty |= touches_turn_message || shifts_later_user_row;
                        } else if items.is_empty()
                            && from_index.saturating_add(*delete_count)
                                >= self.transcript.cursor.start_index
                        {
                            let overlap = from_index
                                .saturating_add(*delete_count)
                                .saturating_sub(self.transcript.cursor.start_index)
                                .min(self.transcript.items.len());
                            self.invalidate_removed_item_range(0..overlap);
                            self.transcript.items.drain(0..overlap);
                            self.transcript.item_versions.drain(0..overlap);
                            self.transcript.cursor.start_index = *from_index;
                            self.transcript.sync_cursor_end();

                            self.row_cache.sync_user_seq_from(
                                &self.transcript.items,
                                self.transcript.cursor.start_index,
                                0,
                            );

                            summary.items_changed = true;
                            minimap_turns_dirty = true;
                        }
                    }
                    ViewOp::ReplaceSlot { slot } => {
                        match slot {
                            ViewSlotPatch::ActiveTurnStartedAtMs(Some(ts))
                            | ViewSlotPatch::LastModelActivityAtMs(Some(ts)) => bump_activity(*ts),
                            ViewSlotPatch::QueuedPrompts(queued) => {
                                let previous = self
                                    .transcript
                                    .slots
                                    .queued_prompts
                                    .as_deref()
                                    .unwrap_or_default();
                                queued_answers_changed |=
                                    queued_answer_ids(previous) != queued_answer_ids(queued);
                            }
                            _ => {}
                        }

                        self.apply_slot_patch(slot, &mut summary, &mut metrics_changed);
                    }
                }
            }

            self.transcript.cursor.revision = patch.to_revision;
        }

        if media_may_have_changed {
            self.bump_local_media_epoch();
        }

        let mut activity_at_changed = false;
        let mut activity_cleared = false;

        if items_truncated
            && self.transcript.cursor.total_items == 0
            && self.transcript.pending_user_messages.is_empty()
        {
            let next_activity = self
                .transcript
                .slots
                .active_turn_started_at_ms
                .into_iter()
                .chain(self.transcript.slots.last_model_activity_at_ms)
                .filter(|&ts| ts > 0)
                .max();

            if self.transcript.latest_activity_at_ms != next_activity {
                self.transcript.latest_activity_at_ms = next_activity;
                activity_at_changed = true;
                activity_cleared = next_activity.is_none();
            }
        } else if let Some(ts) = batch_activity_at_ms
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

        if metrics_changed {
            cx.emit(ChatViewEvent::MetricsChanged {
                chat_id: self.chat_id.clone(),
                metrics: self.transcript.slots.turn_metrics.clone(),
            });
        }

        let tail_only_base = batch_tail_streaming_only
            && touched_tail_streaming
            && !summary.phase_changed
            && !turn_settled
            && !user_message_arrived;

        if !self.stream.window_visible {
            if summary.items_changed || summary.phase_changed || queued_answers_changed {
                let tail_only = tail_only_base && !queued_answers_changed;

                self.stream.tail_streaming_delta_only = if self.stream.deferred_rows_dirty {
                    self.stream.tail_streaming_delta_only && tail_only
                } else {
                    tail_only
                };

                self.stream.deferred_rows_dirty = true;
            }

            if minimap_turns_dirty {
                self.stream.deferred_minimap_dirty = true;
            }
            if self.transcript.slots.plan.is_empty() || !self.is_turn_active() {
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
            self.stream.deferred_rows_dirty = true;
            self.stream.tail_streaming_delta_only = tail_only_base;
        }
        if minimap_turns_dirty {
            self.stream.deferred_minimap_dirty = true;
        }

        if is_urgent {
            self.stream.deferred_flush_task = None;

            if self.stream.has_deferred_updates() {
                self.flush_deferred_stream_updates(cx);
            } else if summary.title_changed || queued_answers_changed {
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

            if let Some(TranscriptItem::AssistantMessage(msg)) = self.transcript.items.last()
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

    pub(super) fn apply_slot_patch(
        &mut self,
        slot: &ViewSlotPatch,
        summary: &mut PatchApplySummary,
        metrics_changed: &mut bool,
    ) {
        if matches!(slot, ViewSlotPatch::Phase(_)) {
            self.transcript.optimistic_previous_phase = None;
        }
        if !self.transcript.slots.apply_patch(slot, false) {
            return;
        }

        match slot {
            ViewSlotPatch::Phase(next_phase) => {
                summary.phase_changed = true;
                summary.composer_slots_changed = true;
                let is_terminal = matches!(
                    *next_phase,
                    ChatPhase::Error | ChatPhase::AuthRequired | ChatPhase::Closed
                );
                let is_idle_after_ack = matches!(*next_phase, ChatPhase::Idle | ChatPhase::Ready)
                    && self.transcript.pending_user_messages.is_empty();

                if is_terminal || is_idle_after_ack {
                    self.transcript.pending_status_label = None;
                    self.transcript.optimistic_turn_started_at_ms = None;
                }
            }
            ViewSlotPatch::Title(_) => summary.title_changed = true,
            ViewSlotPatch::Plan(_) => {
                summary.items_changed = true;
                summary.composer_slots_changed = true;
            }
            ViewSlotPatch::PendingPermissions(_)
            | ViewSlotPatch::PendingQuestions(_)
            | ViewSlotPatch::PendingUrlElicitations(_) => {
                self.transcript.rebuild_attention_subagents();
                summary.items_changed = true;
                summary.composer_slots_changed = true;
            }
            ViewSlotPatch::TurnMetrics(_) => *metrics_changed = true,
            ViewSlotPatch::RewindCapabilities(_) => summary.items_changed = true,
            ViewSlotPatch::ActiveTurnStartedAtMs(_) | ViewSlotPatch::CanBackgroundTools(_) => {}
            ViewSlotPatch::ConfigOptions(_)
            | ViewSlotPatch::Commands(_)
            | ViewSlotPatch::Usage(_)
            | ViewSlotPatch::ContextComposition(_)
            | ViewSlotPatch::SessionStats(_)
            | ViewSlotPatch::LastError(_)
            | ViewSlotPatch::SupportsImages(_)
            | ViewSlotPatch::QueuedPrompts(_)
            | ViewSlotPatch::QueuePausedReason(_)
            | ViewSlotPatch::SteeringMode(_)
            | ViewSlotPatch::LastModelActivityAtMs(_)
            | ViewSlotPatch::Subagents(_)
            | ViewSlotPatch::BackgroundTasks(_)
            | ViewSlotPatch::LatestPlanArtifact(_) => summary.composer_slots_changed = true,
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
        self.prepend_history_page_with_preparsed(
            older_items,
            new_start_index,
            total_items,
            PreparsedTranscriptMarkdown::default(),
            cx,
        );
    }

    /// Prepends an older SQLite transcript page from an immutable `PreparsedHistoryItems` batch
    /// without recomputing `ContentDigest` on the UI thread.
    pub fn prepend_preparsed_history_page(
        &mut self,
        prepared: PreparsedHistoryItems,
        new_start_index: usize,
        total_items: usize,
        cx: &mut Context<Self>,
    ) {
        let (older_items, preparsed) = prepared.into_parts();

        self.prepend_history_page_with_preparsed(
            older_items,
            new_start_index,
            total_items,
            preparsed,
            cx,
        );
    }

    /// Prepends an older SQLite transcript page using markdown blocks pre-parsed off the UI thread.
    pub fn prepend_history_page_with_preparsed(
        &mut self,
        older_items: Vec<TranscriptItem>,
        new_start_index: usize,
        total_items: usize,
        mut preparsed: PreparsedTranscriptMarkdown,
        cx: &mut Context<Self>,
    ) {
        self.viewport.loading_older_history = false;

        if older_items.is_empty() || new_start_index >= self.transcript.cursor.start_index {
            self.transcript.cursor.start_index =
                self.transcript.cursor.start_index.min(new_start_index);
            cx.notify();
            return;
        }

        // Freeze scroll anchor before prepending rows so the viewport never jumps upward.
        self.list_state.freeze_scroll_position();
        let mut merged_versions =
            Vec::with_capacity(older_items.len() + self.transcript.item_versions.len());
        let mut prepended_tool_diffs = false;

        for (offset, item) in older_items.iter().enumerate() {
            if let TranscriptItem::UserMessage(user) = item {
                self.row_cache
                    .user_seq_by_id
                    .insert(user.id.clone(), new_start_index + offset);
            } else if item_has_tool_diffs(item) {
                prepended_tool_diffs = true;
            }

            merged_versions.push(self.transcript.alloc_item_version());
        }

        if prepended_tool_diffs {
            self.row_cache.changed_file_count.set(None);
        }

        merged_versions.append(&mut self.transcript.item_versions);
        self.transcript.item_versions = merged_versions;

        let mut merged = Vec::with_capacity(older_items.len() + self.transcript.items.len());
        merged.extend(older_items);
        merged.append(&mut self.transcript.items);
        self.transcript.items = merged;
        self.transcript.cursor.start_index = new_start_index;
        self.transcript.cursor.total_items =
            total_items.max(self.transcript.cursor.start_index + self.transcript.items.len());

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

    pub fn mark_history_load_failed(&mut self, cx: &mut Context<Self>) {
        if self.viewport.loading_older_history {
            self.viewport.loading_older_history = false;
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

fn stream_fields_mut(item: &mut TranscriptItem) -> Option<(&mut String, &mut bool, bool)> {
    match item {
        TranscriptItem::AssistantMessage(msg) => Some((&mut msg.text, &mut msg.streaming, true)),
        TranscriptItem::Thought(thought) => {
            Some((&mut thought.text, &mut thought.streaming, false))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui::{AppContext as _, Entity, TestAppContext, WindowAppearance};
    use nmd_base::id::{ChatId, TranscriptItemId};
    use nmd_i18n::{ResolvedLocale, UiLocale};
    use nmd_protocol::chat::{
        AssistantMessageItem, ChatPatch, ChatPhase, ChatSnapshot, TranscriptItem, ViewCursor,
        ViewOp, ViewSlots,
    };
    use nmd_protocol::state::ChatWidthPreference;

    use super::ChatView;
    use crate::grouper::{AssistantRow, PreparedRow, preparse_transcript_markdown};
    use crate::markdown::MarkdownBlock;

    fn init_env(cx: &mut TestAppContext) {
        cx.update(|cx| {
            nmd_ui::init(cx, WindowAppearance::Light);
            UiLocale::init(cx, ResolvedLocale::En);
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
}
