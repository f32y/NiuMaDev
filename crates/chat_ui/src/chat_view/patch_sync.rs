//! Snapshot/patch ingestion, streaming frame pacing, optimistic turns, minimap sync, and caches.

use std::mem;
use std::rc::Rc;
use std::time::Duration;

use gpui::{AnyWindowHandle, AppContext, Context, FollowMode, SharedString};
use nmd_base::id::{BackgroundTaskId, TranscriptItemId};
use nmd_chat_core::truncate_preview_text;
use nmd_protocol::chat::{
    BlobRef, ChatPatch, ChatPhase, ChatSnapshot, ChatTurnMetrics, FileReference, QueuedPromptItem,
    ToolCallStatus, ToolCallType, TranscriptItem, UserMessageItem, ViewOp, ViewSlotPatch,
    derive_last_chat_activity_at_ms, transcript_item_activity_at_ms,
};
use nmd_protocol::state::{ChatWidthPreference, FrameRateLimit};
use nmd_ui::ActiveTheme;
use rustc_hash::FxHashSet;
use smallvec::SmallVec;

use super::{
    ChatView, ChatViewEvent, InFlightAssistantParse, MessageActionTarget, PatchApplySummary,
    PendingAssistantParse, latest_message_action_index, now_ms,
};
use crate::background_task_card::BackgroundTaskOutputState;
use crate::grouper::{
    AssistantParseJob, AssistantParseMode, AssistantParsedResult, GrouperUpdate,
    PendingStatusInput, PreparedRow, PreparsedChatSnapshot, PreparsedHistoryItems,
    PreparsedTranscriptMarkdown,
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

impl ChatView {
    pub(super) fn clear_pinned_jump(&mut self) {
        self.pinned_jump_turn = None;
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
            self.grouper.rows(),
            &self.cached_user_seq_by_id,
            &mut self.minimap_preview_cache,
        );

        let merged = merge_outline_with_loaded_turns(
            &self.outline_entries,
            &loaded,
            self.cursor.start_index,
        );

        let turns_changed = *self.minimap_turns != merged;
        let prev_len = self.minimap_turns.len();

        if turns_changed {
            self.cached_minimap_text_bytes = merged
                .iter()
                .map(|turn| {
                    turn.user_preview.len() + turn.assistant_preview.as_deref().map_or(0, str::len)
                })
                .sum();

            self.minimap_turns = Rc::from(merged);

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

    /// Updates only the final minimap turn's `assistant_preview` when no user turns changed,
    /// avoiding full loaded/outline turn rebuilds during streaming or reply finalization.
    fn try_update_tail_minimap_preview(&mut self, cx: &mut Context<Self>) -> bool {
        if self.compact_subagent_mode {
            return true;
        }

        let Some(last_turn) = self.minimap_turns.last() else {
            return false;
        };

        let Some(last_user_row_ix) = last_turn.row_index else {
            return false;
        };

        let rows = self.grouper.rows();

        let matches_last_user = rows.get(last_user_row_ix).is_some_and(|row| {
            matches!(
                row.as_ref(),
                PreparedRow::UserMessage(user) if user.item_id == last_turn.item_id
            )
        });

        if !matches_last_user {
            return false;
        }

        if rows[last_user_row_ix + 1..]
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
            let prev_len = last_turn.assistant_preview.as_deref().map_or(0, str::len);
            let next_len = next_preview.as_deref().map_or(0, str::len);

            self.cached_minimap_text_bytes = self
                .cached_minimap_text_bytes
                .saturating_sub(prev_len)
                .saturating_add(next_len);

            let mut next_turns = self.minimap_turns.to_vec();

            if let Some(tail) = next_turns.last_mut() {
                tail.assistant_preview = next_preview;
            }

            self.minimap_turns = Rc::from(next_turns);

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

    pub(super) fn set_plan_docked(&mut self, docked: bool, cx: &mut Context<Self>) {
        if self.plan_docked != docked {
            self.plan_docked = docked;

            cx.emit(ChatViewEvent::PlanDockedChanged {
                chat_id: self.chat_id.clone(),
                docked,
            });
        }
    }

    pub(super) fn set_subagents_docked(&mut self, docked: bool, cx: &mut Context<Self>) {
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

    pub(super) fn compute_active_action_target(&self) -> Option<MessageActionTarget> {
        if let Some((_, target)) = &self.hovered_message_row
            && self.target_has_actions(target)
        {
            return Some(target.clone());
        }

        self.latest_action_target()
    }

    pub(super) fn refresh_row_index_caches(&mut self) {
        let rows = self.grouper.rows();

        self.rows_generation = self.rows_generation.wrapping_add(1);
        self.find_content_generation = self.find_content_generation.wrapping_add(1);

        self.cached_row_index_by_key.clear();
        self.cached_row_index_by_key.reserve(rows.len());

        self.cached_row_index_key_bytes = 0;

        self.cached_turns_with_footer.clear();

        self.cached_inline_plan_row_index = None;

        self.cached_active_subagent_row_indices.clear();

        for (idx, row) in rows.iter().enumerate() {
            let key = row.key().clone();
            let key_len = key.len();

            if self.cached_row_index_by_key.insert(key, idx).is_none() {
                self.cached_row_index_key_bytes =
                    self.cached_row_index_key_bytes.saturating_add(key_len);
            }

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

    pub(super) fn clear_hovered_message_row(&mut self, cx: &mut Context<Self>) {
        if self.hovered_message_row.take().is_none() {
            return;
        }

        let next_active = self.compute_active_action_target();

        if self.cached_active_action_target != next_active {
            self.cached_active_action_target = next_active;

            cx.notify();
        }
    }

    pub(super) fn target_has_actions(&self, target: &MessageActionTarget) -> bool {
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

    pub(super) fn turn_reply_preview(&self, turn: u32) -> Option<SharedString> {
        let preview = self
            .grouper
            .rows()
            .iter()
            .rev()
            .find_map(|row| match row.as_ref() {
                PreparedRow::AssistantMarkdown(assistant) if assistant.turn == turn => {
                    assistant.preview_text.as_deref()
                }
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

        let within_sync_budget = total_bytes <= SYNC_COPY_MAX_BYTES && {
            let mut lines = 0usize;

            for part in &parts {
                for _ in part.lines() {
                    lines += 1;

                    if lines > SYNC_COPY_MAX_LINES {
                        break;
                    }
                }

                if lines > SYNC_COPY_MAX_LINES {
                    break;
                }
            }

            lines <= SYNC_COPY_MAX_LINES
        };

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

        let pending_item = UserMessageItem {
            id: id.clone(),
            turn: next_turn,
            text,
            attachments,
            references: references_opt,
            created_at_ms: created_at,
        };

        self.cached_pending_user_bytes = self
            .cached_pending_user_bytes
            .saturating_add(mem::size_of::<UserMessageItem>() + pending_item.text.capacity());

        self.pending_user_messages.push(pending_item);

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

        let update = self.reconcile_rows_and_schedule(false, cx);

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

        let mut kept_bytes = 0usize;

        self.pending_user_messages.retain(|item| {
            let keep = &item.id != item_id;

            if keep {
                kept_bytes = kept_bytes
                    .saturating_add(mem::size_of::<UserMessageItem>() + item.text.capacity());
            }

            keep
        });

        self.cached_pending_user_bytes = kept_bytes;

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
            let update = self.reconcile_rows_and_schedule(false, cx);

            self.apply_list_update(update, false);
            self.rebuild_minimap_turns(cx);

            cx.notify();
        }
    }

    pub(super) fn effective_turn_started_at_ms(&self) -> Option<u64> {
        self.slots
            .active_turn_started_at_ms
            .or(self.optimistic_turn_started_at_ms)
            .or_else(|| self.items.last().map(TranscriptItem::created_at_ms))
    }

    pub(super) fn active_pending_status(&self) -> Option<PendingStatusInput> {
        if !self.is_turn_active() {
            return None;
        }

        let waiting_input = self.slots.first_blocking_question().is_some()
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

    pub(super) fn has_active_subagent_rows(&self) -> bool {
        !self.cached_active_subagent_row_indices.is_empty()
    }

    pub(super) fn has_active_subagents(&self) -> bool {
        self.slots
            .subagents
            .as_deref()
            .is_some_and(|list| list.iter().any(|item| item.status.is_active()))
            || self.has_active_subagent_rows()
    }

    pub(super) fn should_tick_elapsed(&self) -> bool {
        if !self.window_visible {
            return false;
        }

        let active_turn = self.is_turn_active()
            && self.slots.phase != ChatPhase::AwaitingPermission
            && self.slots.pending_permissions.is_empty();

        active_turn || self.has_active_subagent_rows()
    }

    pub(super) fn sync_elapsed_ticker(&mut self, cx: &mut Context<Self>) {
        sync_elapsed_ticker(
            self,
            cx,
            |this| &mut this.elapsed_ticker,
            Self::should_tick_elapsed,
        );
    }

    fn alloc_item_version(&mut self) -> u64 {
        let ver = self.next_item_version;

        self.next_item_version = self.next_item_version.wrapping_add(1).max(1);

        ver
    }

    fn rebuild_item_tracking(&mut self) {
        self.item_bytes.clear();
        self.item_bytes.reserve(self.items.len());
        self.item_versions.clear();
        self.item_versions.reserve(self.items.len());
        self.cached_user_seq_by_id.clear();

        let mut total = 0usize;

        for (offset, item) in self.items.iter().enumerate() {
            if let TranscriptItem::UserMessage(user) = item {
                self.cached_user_seq_by_id
                    .insert(user.id.clone(), self.cursor.start_index + offset);
            }

            let bytes = item.estimated_bytes();

            total = total.saturating_add(bytes);

            self.item_bytes.push(bytes);

            let ver = self.next_item_version;

            self.next_item_version = self.next_item_version.wrapping_add(1).max(1);

            self.item_versions.push(ver);
        }

        self.cached_items_bytes = total;

        self.cached_changed_file_count.set(None);
    }

    fn sync_user_seq_index_from(&mut self, from_local_idx: usize) {
        let start = self.cursor.start_index;

        for (offset, item) in self.items[from_local_idx..].iter().enumerate() {
            if let TranscriptItem::UserMessage(user) = item {
                self.cached_user_seq_by_id
                    .insert(user.id.clone(), start + from_local_idx + offset);
            }
        }
    }

    fn refresh_item_bytes_and_version_at(&mut self, idx: usize) {
        if let Some(item) = self.items.get(idx) {
            let next_bytes = item.estimated_bytes();

            if let Some(slot) = self.item_bytes.get_mut(idx) {
                self.cached_items_bytes = self
                    .cached_items_bytes
                    .saturating_sub(*slot)
                    .saturating_add(next_bytes);

                *slot = next_bytes;
            }

            let next_ver = self.alloc_item_version();

            if let Some(ver_slot) = self.item_versions.get_mut(idx) {
                *ver_slot = next_ver;
            }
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
        self.reconcile_count.set(self.reconcile_count.get() + 1);

        let fast_tail_only = mem::take(&mut self.tail_streaming_delta_only);

        if fast_tail_only && preparsed.is_none() {
            let fast_update = match self.items.last() {
                Some(TranscriptItem::Thought(thought)) => {
                    self.grouper.try_fast_update_streaming_thought(thought)
                }
                _ => None,
            };

            if let Some(update) = fast_update {
                if !matches!(update, GrouperUpdate::NoChange) {
                    self.rows_generation = self.rows_generation.wrapping_add(1);
                    self.find_content_generation = self.find_content_generation.wrapping_add(1);
                }

                return update;
            }
        }

        let pending_status = self.active_pending_status();

        let update = self.grouper.reconcile_with_versions_and_preparsed_mode(
            &self.items,
            Some(&self.item_versions),
            preparsed,
            &self.pending_user_messages,
            pending_status.as_ref(),
            &self.slots.plan,
            self.is_turn_active(),
            self.fork_info.as_ref(),
            parse_mode,
            needed_parses,
        );

        if !matches!(update, GrouperUpdate::NoChange) {
            self.refresh_row_index_caches();
        }

        update
    }

    fn invalidate_assistant_parse_item(&mut self, item_id: &TranscriptItemId) {
        self.grouper.invalidate_assistant_parse_cache(item_id);

        let slot = self
            .assistant_parse_slots
            .entry(item_id.clone())
            .or_default();

        slot.item_gen = slot.item_gen.wrapping_add(1);
        slot.in_flight = None;
        slot.pending_followup = None;
        slot.last_applied_version = 0;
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
        let found = self
            .items
            .iter()
            .enumerate()
            .rev()
            .find_map(|(idx, item)| match item {
                TranscriptItem::AssistantMessage(msg) if &msg.id == item_id => Some((idx, msg)),
                _ => None,
            });

        let Some((idx, msg)) = found else {
            return false;
        };

        if msg.text.is_empty() {
            return false;
        }

        let item_version = self.item_versions[idx];
        let streaming = msg.streaming;
        let epoch = self.assistant_parse_epoch;

        if self
            .grouper
            .assistant_row_has_parsed_state(item_id, item_version, streaming)
        {
            return false;
        }

        let slot = self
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

        let existing_prefix = self.grouper.stream_prefix_for(item_id);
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
        if self.assistant_parse_epoch != epoch {
            return;
        }

        let item_id = parsed.item_id.clone();

        let Some(slot) = self.assistant_parse_slots.get_mut(&item_id) else {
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

        let followup = if is_current_in_flight {
            slot.pending_followup.take()
        } else {
            None
        };

        if !self.window_visible {
            self.deferred_rows_dirty = true;

            if refresh_minimap {
                self.deferred_minimap_dirty = true;
            }

            return;
        }

        let found_item = self
            .items
            .iter()
            .enumerate()
            .rev()
            .find_map(|(idx, item)| match item {
                TranscriptItem::AssistantMessage(msg) if msg.id == item_id => Some((idx, msg)),
                _ => None,
            });

        let Some((idx, msg)) = found_item else {
            self.assistant_parse_slots.remove(&item_id);

            return;
        };

        let current_version = self.item_versions[idx];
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
                self.reconcile_count.set(self.reconcile_count.get() + 1);
            }

            let update = self.grouper.apply_background_assistant_parse(msg, parsed);

            let applied_update = if let Some(update) = update {
                if !matches!(update, GrouperUpdate::NoChange) {
                    self.rows_generation = self.rows_generation.wrapping_add(1);
                    self.find_content_generation = self.find_content_generation.wrapping_add(1);
                }

                update
            } else {
                // Row did not exist yet (for example, message started empty); reconcile once to
                // insert the row using the staged `ready_background_parses` entry in O(1).
                let update =
                    self.reconcile_rows_with_mode(None, AssistantParseMode::DeferAll, None);

                if count_reconcile {
                    self.reconcile_count
                        .set(self.reconcile_count.get().saturating_sub(1));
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
            && !self
                .grouper
                .assistant_row_has_parsed_state(&item_id, current_version, false)
        {
            self.schedule_assistant_parse(&item_id, false, refresh_minimap, cx);
        }
    }

    pub(super) fn clear_acknowledged_pending(&mut self, arrived_user_text: &str) {
        if let Some(pos) = self
            .pending_user_messages
            .iter()
            .position(|pending| pending.text.trim() == arrived_user_text.trim())
        {
            let removed = self.pending_user_messages.remove(pos);

            self.cached_pending_user_bytes = self
                .cached_pending_user_bytes
                .saturating_sub(mem::size_of::<UserMessageItem>() + removed.text.capacity());

            self.pending_status_label = None;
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
        let prev_phase = self.slots.phase;
        let prev_title = self.slots.title.clone();
        let prev_metrics = self.slots.turn_metrics.clone();

        self.cursor = snapshot.cursor;
        self.items = snapshot.items;
        self.slots = snapshot.slots;

        self.rebuild_item_tracking();
        self.minimap_preview_cache.clear();
        self.find.row_input_cache.clear();

        self.bump_local_media_epoch();

        self.rebuild_attention_subagents();

        self.optimistic_previous_phase = None;
        self.hovered_message_row = None;
        self.loading_older_history = false;

        if !self.bg_task_outputs.is_empty() {
            let live_bg_ids: FxHashSet<&BackgroundTaskId> = self
                .items
                .iter()
                .filter_map(|item| match item {
                    TranscriptItem::BackgroundTask(task) => Some(&task.task_id),
                    _ => None,
                })
                .collect();

            let mut kept_bytes = 0usize;

            self.bg_task_outputs.retain(|id, state| {
                let keep = matches!(state, BackgroundTaskOutputState::Loaded(_))
                    && live_bg_ids.contains(id);

                if keep {
                    kept_bytes = kept_bytes.saturating_add(Self::bg_task_output_entry_bytes(state));
                }

                keep
            });

            self.cached_bg_task_outputs_bytes = kept_bytes;
        }

        self.clear_deferred_stream_flush(true);

        self.assistant_parse_epoch = self.assistant_parse_epoch.wrapping_add(1);

        self.assistant_parse_slots.clear();
        self.grouper.clear_background_parse_state();

        self.last_stream_reconcile_at = None;

        self.stream_fade_items.clear();
        self.stream_fade_states.borrow_mut().clear();

        for item in &self.items {
            match item {
                TranscriptItem::AssistantMessage(msg) if msg.streaming => {
                    self.stream_fade_items.insert(
                        msg.id.clone(),
                        StreamFadeItemState::Streaming {
                            animate_initial: false,
                            last_update_at: None,
                        },
                    );
                }
                TranscriptItem::Thought(thought) if thought.streaming => {
                    self.stream_fade_items.insert(
                        thought.id.clone(),
                        StreamFadeItemState::Streaming {
                            animate_initial: false,
                            last_update_at: None,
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

        let preparsed_opt = (!preparsed.is_empty()).then_some(&mut preparsed);

        let update =
            self.reconcile_rows_with_mode(preparsed_opt, AssistantParseMode::SyncFallback, None);

        self.apply_list_update(update, true);

        self.selection = None;
        self.selection_menu_open = false;
        self.popup_menu = None;
        self.selection_extract_seq = self.selection_extract_seq.wrapping_add(1);
        *self.cached_selection_meta.borrow_mut() = None;

        self.list_state.set_follow_mode(FollowMode::Tail);

        self.show_scroll_to_bottom = false;
        self.scrolling_to_bottom = false;
        self.pinned_jump_turn = None;

        self.reconcile_docked_presence(cx);

        self.rebuild_minimap_turns(cx);
        self.sync_elapsed_ticker(cx);

        let prev_latest_activity = self.latest_activity_at_ms;

        self.latest_activity_at_ms = derive_last_chat_activity_at_ms(&self.items)
            .into_iter()
            .chain(self.slots.active_turn_started_at_ms)
            .chain(self.slots.last_model_activity_at_ms)
            .filter(|&ts| ts > 0)
            .max();

        let activity_cleared = prev_latest_activity.is_some()
            && self.latest_activity_at_ms.is_none()
            && self.cursor.total_items == 0;

        cx.emit(ChatViewEvent::SlotsChanged {
            chat_id: self.chat_id.clone(),
            phase_changed: prev_phase != self.slots.phase,
            title_changed: prev_title != self.slots.title,
            composer_slots_changed: true,
            activity_cleared,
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
        let mut media_may_have_changed = false;
        let mut user_message_arrived = false;
        let mut metrics_changed = false;
        let mut queued_answers_changed = false;
        let mut minimap_turns_dirty = false;
        let mut items_truncated = false;
        let mut batch_activity_at_ms: Option<u64> = None;

        let mut batch_tail_streaming_only =
            !self.deferred_rows_dirty || self.tail_streaming_delta_only;

        let mut touched_tail_streaming = false;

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
                        let mut mutated_idx: Option<usize> = None;

                        let last_idx = self.items.len().checked_sub(1);

                        if let Some((idx, item)) = self
                            .items
                            .iter_mut()
                            .enumerate()
                            .rev()
                            .find(|(_, candidate)| candidate.id() == item_id)
                        {
                            match item {
                                TranscriptItem::AssistantMessage(msg) => {
                                    msg.text.push_str(delta);

                                    summary.items_changed = true;
                                    appended_stream = true;
                                    mutated_idx = Some(idx);

                                    if Some(idx) == last_idx && msg.streaming {
                                        touched_tail_streaming = true;
                                    } else {
                                        batch_tail_streaming_only = false;
                                    }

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
                                    mutated_idx = Some(idx);

                                    if Some(idx) == last_idx && thought.streaming {
                                        touched_tail_streaming = true;
                                    } else {
                                        batch_tail_streaming_only = false;
                                    }
                                }
                                _ => {
                                    batch_tail_streaming_only = false;
                                }
                            }
                        }

                        if let Some(idx) = mutated_idx {
                            self.refresh_item_bytes_and_version_at(idx);
                        }

                        if appended_stream {
                            self.mark_item_streaming(item_id, fade_now, fade_duration_ms, true);
                        }
                    }
                    ViewOp::SetStreaming { item_id, streaming } => {
                        batch_tail_streaming_only = false;

                        let mut changed_stream_state = false;
                        let mut mutated_idx: Option<usize> = None;

                        if let Some((idx, item)) = self
                            .items
                            .iter_mut()
                            .enumerate()
                            .rev()
                            .find(|(_, candidate)| candidate.id() == item_id)
                        {
                            match item {
                                TranscriptItem::AssistantMessage(msg)
                                    if msg.streaming != *streaming =>
                                {
                                    msg.streaming = *streaming;
                                    summary.items_changed = true;
                                    changed_stream_state = true;
                                    mutated_idx = Some(idx);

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
                                    mutated_idx = Some(idx);
                                }
                                _ => {}
                            }
                        }

                        if let Some(idx) = mutated_idx {
                            self.refresh_item_bytes_and_version_at(idx);
                        }

                        if changed_stream_state {
                            if *streaming {
                                self.mark_item_streaming(
                                    item_id,
                                    fade_now,
                                    fade_duration_ms,
                                    false,
                                );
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
                        batch_tail_streaming_only = false;

                        if *delete_count > 0 {
                            items_truncated = true;
                        }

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
                                        media_may_have_changed = true;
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
                                                fade_now,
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
                                                fade_now,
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
                                    TranscriptItem::ToolCall(tool) => {
                                        self.pending_status_label = None;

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

                            let touches_turn_message = self.items[local_start..local_end]
                                .iter()
                                .chain(items.iter())
                                .any(|item| {
                                    matches!(
                                        item,
                                        TranscriptItem::UserMessage(_)
                                            | TranscriptItem::AssistantMessage(_)
                                    )
                                });

                            let shifts_later_user_row = self.items[local_end..]
                                .iter()
                                .any(|item| matches!(item, TranscriptItem::UserMessage(_)));

                            let removed_bytes: usize =
                                self.item_bytes[local_start..local_end].iter().sum();

                            let new_bytes: Vec<usize> =
                                items.iter().map(TranscriptItem::estimated_bytes).collect();

                            let added_bytes: usize = new_bytes.iter().sum();

                            let mut new_versions = Vec::with_capacity(items.len());

                            for _ in 0..items.len() {
                                new_versions.push(self.alloc_item_version());
                            }

                            let touches_tool_diffs = self.items[local_start..local_end]
                                .iter()
                                .chain(items.iter())
                                .any(|item| {
                                    matches!(
                                        item,
                                        TranscriptItem::ToolCall(tool)
                                            if tool
                                                .diffs
                                                .as_ref()
                                                .is_some_and(|diffs| !diffs.is_empty())
                                    )
                                });

                            if touches_tool_diffs {
                                self.cached_changed_file_count.set(None);
                            }

                            let mut invalidated_assistant_ids: Vec<TranscriptItemId> = Vec::new();
                            let mut removed_user_ids: Vec<TranscriptItemId> = Vec::new();

                            for existing in &self.items[local_start..local_end] {
                                match existing {
                                    TranscriptItem::AssistantMessage(msg) => {
                                        invalidated_assistant_ids.push(msg.id.clone());
                                    }
                                    TranscriptItem::UserMessage(user) => {
                                        removed_user_ids.push(user.id.clone());
                                    }
                                    _ => {}
                                }
                            }

                            for incoming in items {
                                if let TranscriptItem::AssistantMessage(msg) = incoming {
                                    invalidated_assistant_ids.push(msg.id.clone());
                                }
                            }

                            for id in invalidated_assistant_ids {
                                self.invalidate_assistant_parse_item(&id);
                            }

                            for id in removed_user_ids {
                                self.cached_user_seq_by_id.remove(&id);
                            }

                            let incoming_has_user = items
                                .iter()
                                .any(|item| matches!(item, TranscriptItem::UserMessage(_)));

                            let len_changed = (local_end - local_start) != items.len();

                            self.items
                                .splice(local_start..local_end, items.iter().cloned());

                            if incoming_has_user || (len_changed && shifts_later_user_row) {
                                self.sync_user_seq_index_from(local_start);
                            }

                            self.item_bytes.splice(local_start..local_end, new_bytes);

                            self.item_versions
                                .splice(local_start..local_end, new_versions);

                            self.cached_items_bytes = self
                                .cached_items_bytes
                                .saturating_sub(removed_bytes)
                                .saturating_add(added_bytes);

                            self.cursor.end_index = self.cursor.start_index + self.items.len();
                            self.cursor.total_items = self.cursor.end_index;
                            summary.items_changed = true;

                            if touches_turn_message || shifts_later_user_row {
                                minimap_turns_dirty = true;
                            }
                        } else if items.is_empty()
                            && from_index.saturating_add(*delete_count) >= self.cursor.start_index
                        {
                            let overlap = from_index
                                .saturating_add(*delete_count)
                                .saturating_sub(self.cursor.start_index)
                                .min(self.items.len());

                            let removed_bytes: usize = self.item_bytes[0..overlap].iter().sum();

                            let mut drained_assistant_ids: Vec<TranscriptItemId> = Vec::new();
                            let mut drained_user_ids: Vec<TranscriptItemId> = Vec::new();
                            let mut drained_tool_diffs = false;

                            for item in &self.items[0..overlap] {
                                match item {
                                    TranscriptItem::AssistantMessage(msg) => {
                                        drained_assistant_ids.push(msg.id.clone());
                                    }
                                    TranscriptItem::UserMessage(user) => {
                                        drained_user_ids.push(user.id.clone());
                                    }
                                    TranscriptItem::ToolCall(tool)
                                        if tool
                                            .diffs
                                            .as_ref()
                                            .is_some_and(|diffs| !diffs.is_empty()) =>
                                    {
                                        drained_tool_diffs = true;
                                    }
                                    _ => {}
                                }
                            }

                            if drained_tool_diffs {
                                self.cached_changed_file_count.set(None);
                            }

                            for id in drained_assistant_ids {
                                self.invalidate_assistant_parse_item(&id);
                            }

                            for id in drained_user_ids {
                                self.cached_user_seq_by_id.remove(&id);
                            }

                            self.items.drain(0..overlap);
                            self.item_bytes.drain(0..overlap);
                            self.item_versions.drain(0..overlap);

                            self.cached_items_bytes =
                                self.cached_items_bytes.saturating_sub(removed_bytes);

                            self.cursor.start_index = *from_index;
                            self.cursor.end_index = self.cursor.start_index + self.items.len();
                            self.cursor.total_items = self.cursor.end_index;

                            self.sync_user_seq_index_from(0);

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
                            ViewSlotPatch::QueuedPrompts(queued) => {
                                let previous =
                                    self.slots.queued_prompts.as_deref().unwrap_or_default();

                                queued_answers_changed |=
                                    queued_answer_ids(previous) != queued_answer_ids(queued);
                            }
                            _ => {}
                        }

                        self.apply_slot_patch(slot, &mut summary, &mut metrics_changed);
                    }
                }
            }

            self.cursor.revision = patch.to_revision;
        }

        if media_may_have_changed {
            self.bump_local_media_epoch();
        }

        let mut activity_at_changed = false;
        let mut activity_cleared = false;

        if items_truncated && self.cursor.total_items == 0 && self.pending_user_messages.is_empty()
        {
            let next_activity = self
                .slots
                .active_turn_started_at_ms
                .into_iter()
                .chain(self.slots.last_model_activity_at_ms)
                .filter(|&ts| ts > 0)
                .max();

            if self.latest_activity_at_ms != next_activity {
                self.latest_activity_at_ms = next_activity;
                activity_at_changed = true;
                activity_cleared = next_activity.is_none();
            }
        } else if let Some(ts) = batch_activity_at_ms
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
                activity_cleared,
            });
        }

        if metrics_changed {
            cx.emit(ChatViewEvent::MetricsChanged {
                chat_id: self.chat_id.clone(),
                metrics: self.slots.turn_metrics.clone(),
            });
        }

        if !self.window_visible {
            if summary.items_changed || summary.phase_changed || queued_answers_changed {
                let tail_only = batch_tail_streaming_only
                    && touched_tail_streaming
                    && !summary.phase_changed
                    && !turn_settled
                    && !user_message_arrived
                    && !queued_answers_changed;

                self.tail_streaming_delta_only = if self.deferred_rows_dirty {
                    self.tail_streaming_delta_only && tail_only
                } else {
                    tail_only
                };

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

            self.tail_streaming_delta_only = batch_tail_streaming_only
                && touched_tail_streaming
                && !summary.phase_changed
                && !turn_settled
                && !user_message_arrived;
        }

        if minimap_turns_dirty {
            self.deferred_minimap_dirty = true;
        }

        if is_urgent {
            self.deferred_flush_task = None;

            if self.deferred_rows_dirty || self.deferred_minimap_dirty {
                self.flush_deferred_stream_updates(cx);
            } else if summary.title_changed || queued_answers_changed {
                cx.notify();
            }
        } else if needs_row_reconcile {
            self.schedule_paced_stream_flush(cx);
        }

        summary
    }

    pub(super) fn clear_deferred_stream_flush(&mut self, clear_dirty: bool) {
        if clear_dirty {
            self.deferred_rows_dirty = false;
            self.deferred_minimap_dirty = false;
            self.tail_streaming_delta_only = false;
        }

        self.deferred_flush_task = None;
        self.pending_vsync_flush = false;
        self.vsync_flush_generation = self.vsync_flush_generation.wrapping_add(1);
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
        if !self.window_visible {
            return;
        }

        let rows_dirty = self.deferred_rows_dirty;
        let minimap_dirty = self.deferred_minimap_dirty;
        let fast_tail_only = self.tail_streaming_delta_only;

        self.clear_deferred_stream_flush(true);

        if !rows_dirty && !minimap_dirty {
            return;
        }

        self.last_stream_reconcile_at = Some(cx.background_executor().now());

        if rows_dirty && fast_tail_only {
            let tail_version = self.item_versions.last().copied();

            if let Some(TranscriptItem::AssistantMessage(msg)) = self.items.last()
                && self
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
            self.tail_streaming_delta_only = fast_tail_only;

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

    pub(super) fn schedule_paced_stream_flush(&mut self, cx: &mut Context<Self>) {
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

    pub(super) fn schedule_interval_flush(&mut self, remaining: Duration, cx: &mut Context<Self>) {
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

    pub(super) fn schedule_vsync_flush(
        &mut self,
        window_handle: AnyWindowHandle,
        cx: &mut Context<Self>,
    ) {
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

    pub(super) fn apply_slot_patch(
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
            ViewSlotPatch::ContextComposition(composition) => {
                if self.slots.context_composition != *composition {
                    self.slots.context_composition = composition.clone();
                    summary.composer_slots_changed = true;
                }
            }
            ViewSlotPatch::SessionStats(stats) => {
                if self.slots.session_stats != *stats {
                    self.slots.session_stats = *stats;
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
                let next = Some(*supported);

                if self.slots.supports_images != next {
                    self.slots.supports_images = next;
                    summary.composer_slots_changed = true;
                }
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
                let next = Some(*mode);

                if self.slots.steering_mode != next {
                    self.slots.steering_mode = next;
                    summary.composer_slots_changed = true;
                }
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
                let next = Some(subagents.clone());

                if self.slots.subagents != next {
                    self.slots.subagents = next;
                    summary.composer_slots_changed = true;
                }
            }
            ViewSlotPatch::BackgroundTasks(tasks) => {
                let next = Some(tasks.clone());

                if self.slots.background_tasks != next {
                    self.slots.background_tasks = next;
                    summary.composer_slots_changed = true;
                }
            }
            ViewSlotPatch::LatestPlanArtifact(artifact) => {
                if self.slots.latest_plan_artifact != *artifact {
                    self.slots.latest_plan_artifact = artifact.clone();
                    summary.composer_slots_changed = true;
                }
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
        self.loading_older_history = false;

        if older_items.is_empty() || new_start_index >= self.cursor.start_index {
            self.cursor.start_index = self.cursor.start_index.min(new_start_index);

            cx.notify();

            return;
        }

        // Freeze scroll anchor before prepending rows so the viewport never jumps upward.
        self.list_state.freeze_scroll_position();

        let mut merged_bytes = Vec::with_capacity(older_items.len() + self.item_bytes.len());
        let mut merged_versions = Vec::with_capacity(older_items.len() + self.item_versions.len());
        let mut added_bytes = 0usize;
        let mut prepended_tool_diffs = false;

        for (offset, item) in older_items.iter().enumerate() {
            match item {
                TranscriptItem::UserMessage(user) => {
                    self.cached_user_seq_by_id
                        .insert(user.id.clone(), new_start_index + offset);
                }
                TranscriptItem::ToolCall(tool)
                    if tool.diffs.as_ref().is_some_and(|diffs| !diffs.is_empty()) =>
                {
                    prepended_tool_diffs = true;
                }
                _ => {}
            }

            let bytes = item.estimated_bytes();

            added_bytes = added_bytes.saturating_add(bytes);

            merged_bytes.push(bytes);
            merged_versions.push(self.alloc_item_version());
        }

        if prepended_tool_diffs {
            self.cached_changed_file_count.set(None);
        }

        merged_bytes.append(&mut self.item_bytes);
        merged_versions.append(&mut self.item_versions);

        self.item_bytes = merged_bytes;
        self.item_versions = merged_versions;
        self.cached_items_bytes = self.cached_items_bytes.saturating_add(added_bytes);

        let mut merged = Vec::with_capacity(older_items.len() + self.items.len());

        merged.extend(older_items);
        merged.append(&mut self.items);

        self.items = merged;
        self.cursor.start_index = new_start_index;
        self.cursor.total_items = total_items.max(self.cursor.start_index + self.items.len());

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

    pub(super) fn reconcile_scroll_chrome(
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
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui::{AppContext as _, TestAppContext, WindowAppearance};
    use nmd_base::id::{ChatId, TranscriptItemId};
    use nmd_i18n::{ResolvedLocale, UiLocale};
    use nmd_protocol::chat::{
        AssistantMessageItem, ChatPatch, ChatPhase, ChatSnapshot, TranscriptItem, ViewCursor,
        ViewOp, ViewSlots,
    };
    use nmd_protocol::state::ChatWidthPreference;

    use super::ChatView;
    use crate::grouper::{PreparedRow, preparse_transcript_markdown};
    use crate::markdown::MarkdownBlock;

    fn init_env(cx: &mut TestAppContext) {
        cx.update(|cx| {
            nmd_ui::init(cx, WindowAppearance::Light);
            UiLocale::init(cx, ResolvedLocale::En);
        });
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
            items: vec![TranscriptItem::AssistantMessage(Box::new(
                AssistantMessageItem {
                    id: TranscriptItemId::from(item_id),
                    turn: 1,
                    text: text.to_string(),
                    images: None,
                    async_questions: None,
                    streaming: true,
                    created_at_ms: 1_000,
                },
            ))],
            slots: ViewSlots {
                phase: ChatPhase::Prompting,
                ..Default::default()
            },
        }
    }

    #[gpui::test]
    async fn streaming_deltas_parse_off_thread_and_finalize_footnotes(cx: &mut TestAppContext) {
        init_env(cx);

        let chat_id = ChatId::from("chat-bg-stream");
        let snapshot = streaming_snapshot(&chat_id, "a1", "See note[^1].\n\nInitial tail");
        let preparsed = preparse_transcript_markdown(&snapshot.items);

        let view = cx.new(|cx| {
            let mut view = ChatView::new(
                chat_id.clone(),
                "Test",
                ChatWidthPreference::Comfortable,
                cx,
            );

            view.apply_snapshot_with_preparsed(snapshot, preparsed, cx);

            view
        });

        // Streaming append schedules background parse without updating blocks synchronously.
        view.update(cx, |view, cx| {
            view.apply_patches_batch(
                &[ChatPatch {
                    chat_id: chat_id.clone(),
                    from_revision: 1,
                    to_revision: 2,
                    ops: vec![ViewOp::AppendText {
                        item_id: TranscriptItemId::from("a1"),
                        delta: "\n\n```rust\nfn stream_chunk() {}\n".to_string(),
                    }],
                }],
                cx,
            );

            let PreparedRow::AssistantMarkdown(row) = view.grouper.rows()[0].as_ref() else {
                panic!("expected assistant row");
            };

            assert!(
                !row.blocks
                    .iter()
                    .any(|b| matches!(b.as_ref(), MarkdownBlock::CodeBlock { .. })),
                "streaming append must not parse new blocks synchronously on UI thread"
            );
        });

        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            let PreparedRow::AssistantMarkdown(row) = view.grouper.rows()[0].as_ref() else {
                panic!("expected assistant row");
            };

            assert!(
                row.blocks
                    .iter()
                    .any(|b| matches!(b.as_ref(), MarkdownBlock::CodeBlock { .. })),
                "background streaming parse should populate code block once settled"
            );
        });

        // Finalizing with a footnote definition keeps previous blocks until background parse ends.
        cx.background_executor
            .advance_clock(Duration::from_millis(20));

        view.update(cx, |view, cx| {
            view.apply_patches_batch(
                &[ChatPatch {
                    chat_id: chat_id.clone(),
                    from_revision: 2,
                    to_revision: 3,
                    ops: vec![
                        ViewOp::AppendText {
                            item_id: TranscriptItemId::from("a1"),
                            delta: "```\n\n[^1]: Resolved off-thread.".to_string(),
                        },
                        ViewOp::SetStreaming {
                            item_id: TranscriptItemId::from("a1"),
                            streaming: false,
                        },
                    ],
                }],
                cx,
            );

            let PreparedRow::AssistantMarkdown(row) = view.grouper.rows()[0].as_ref() else {
                panic!("expected assistant row");
            };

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
            let PreparedRow::AssistantMarkdown(row) = view.grouper.rows()[0].as_ref() else {
                panic!("expected assistant row");
            };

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
        let snapshot = streaming_snapshot(&chat_id, "a1", "Alpha");

        let view = cx.new(|cx| {
            let mut view = ChatView::new(
                chat_id.clone(),
                "Test",
                ChatWidthPreference::Comfortable,
                cx,
            );

            view.apply_snapshot(snapshot, cx);

            view
        });

        // 1. Streaming parse superseded immediately by SetStreaming(false) must not overwrite.
        view.update(cx, |view, cx| {
            view.apply_patches_batch(
                &[ChatPatch {
                    chat_id: chat_id.clone(),
                    from_revision: 1,
                    to_revision: 2,
                    ops: vec![ViewOp::AppendText {
                        item_id: TranscriptItemId::from("a1"),
                        delta: " streaming-part".to_string(),
                    }],
                }],
                cx,
            );

            view.apply_patches_batch(
                &[ChatPatch {
                    chat_id: chat_id.clone(),
                    from_revision: 2,
                    to_revision: 3,
                    ops: vec![
                        ViewOp::AppendText {
                            item_id: TranscriptItemId::from("a1"),
                            delta: " final-part".to_string(),
                        },
                        ViewOp::SetStreaming {
                            item_id: TranscriptItemId::from("a1"),
                            streaming: false,
                        },
                    ],
                }],
                cx,
            );
        });

        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            let PreparedRow::AssistantMarkdown(row) = view.grouper.rows()[0].as_ref() else {
                panic!("expected assistant row");
            };

            assert!(!row.streaming);
            assert_eq!(
                row.preview_text.as_deref(),
                Some("Alpha streaming-part final-part")
            );
        });

        // 2. Replacing an assistant message with the same ID discards older in-flight parse.
        cx.background_executor
            .advance_clock(Duration::from_millis(20));

        view.update(cx, |view, cx| {
            view.apply_patches_batch(
                &[ChatPatch {
                    chat_id: chat_id.clone(),
                    from_revision: 3,
                    to_revision: 4,
                    ops: vec![ViewOp::SpliceItems {
                        from_index: 0,
                        delete_count: 1,
                        items: vec![TranscriptItem::AssistantMessage(Box::new(
                            AssistantMessageItem {
                                id: TranscriptItemId::from("a1"),
                                turn: 1,
                                text: "Replaced first".to_string(),
                                images: None,
                                async_questions: None,
                                streaming: true,
                                created_at_ms: 2_000,
                            },
                        ))],
                    }],
                }],
                cx,
            );

            view.apply_patches_batch(
                &[ChatPatch {
                    chat_id: chat_id.clone(),
                    from_revision: 4,
                    to_revision: 5,
                    ops: vec![ViewOp::SpliceItems {
                        from_index: 0,
                        delete_count: 1,
                        items: vec![TranscriptItem::AssistantMessage(Box::new(
                            AssistantMessageItem {
                                id: TranscriptItemId::from("a1"),
                                turn: 1,
                                text: "Replaced second".to_string(),
                                images: None,
                                async_questions: None,
                                streaming: true,
                                created_at_ms: 2_100,
                            },
                        ))],
                    }],
                }],
                cx,
            );
        });

        // The first replacement's in-flight background job completes now and must be discarded.
        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            let PreparedRow::AssistantMarkdown(row) = view.grouper.rows()[0].as_ref() else {
                panic!("expected assistant row");
            };

            assert_ne!(
                row.preview_text.as_deref(),
                Some("Replaced first"),
                "stale background parse from superseded replacement must be discarded"
            );
        });

        cx.background_executor
            .advance_clock(Duration::from_millis(20));

        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            let PreparedRow::AssistantMarkdown(row) = view.grouper.rows()[0].as_ref() else {
                panic!("expected assistant row");
            };

            assert_eq!(row.preview_text.as_deref(), Some("Replaced second"));
        });

        // 3. Switching/reloading snapshot drops any in-flight parse from the prior epoch.
        cx.background_executor
            .advance_clock(Duration::from_millis(20));

        view.update(cx, |view, cx| {
            view.apply_patches_batch(
                &[ChatPatch {
                    chat_id: chat_id.clone(),
                    from_revision: 5,
                    to_revision: 6,
                    ops: vec![ViewOp::AppendText {
                        item_id: TranscriptItemId::from("a1"),
                        delta: " stale-before-switch".to_string(),
                    }],
                }],
                cx,
            );

            view.apply_snapshot(streaming_snapshot(&chat_id, "a1", "Fresh snapshot"), cx);
        });

        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            let PreparedRow::AssistantMarkdown(row) = view.grouper.rows()[0].as_ref() else {
                panic!("expected assistant row");
            };

            assert_eq!(row.preview_text.as_deref(), Some("Fresh snapshot"));
        });
    }
}
