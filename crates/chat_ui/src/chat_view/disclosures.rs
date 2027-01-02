//! Collapsible disclosure toggles, background task output caching, and targeted row remeasurement.

use std::collections::HashSet;
use std::mem::size_of;
use std::sync::Arc;

use gpui::{Context, SharedString, Window};
use nmd_base::id::{BackgroundTaskId, TranscriptItemId};
use nmd_protocol::chat::{ChatConfigOption, SlashCommand, TranscriptItem};
use rustc_hash::FxHashSet;

use crate::background_task_card::{
    BackgroundTaskOutputState, PreformattedInlineOutput, background_task_needs_lazy_load,
};
use crate::chat_view::{ChatView, ChatViewEvent, LoadedItemDetail};
use crate::diff_card::diff_body_toggle_key;
use crate::diff_summary::INITIAL_VISIBLE_DIFF_FILES;
use crate::disclosures::{DisclosureKind, DisclosureStateExt};
use crate::grouper::{GrouperUpdate, PreparedRow};
use crate::html_frame::{
    HtmlFramePhase, HtmlPreviewAction, close_html_preview, open_html_preview, peek_html_frame,
    reload_html_preview,
};
use crate::markdown::TableColWidths;

impl ChatView {
    pub(super) fn pause_tail_if_active(&self) {
        if self.is_turn_active() {
            self.list_state.pause_following_tail();
        }
    }

    fn remeasure_row_at(&self, pos: usize) {
        self.list_state.remeasure_items(pos..pos + 1);
    }

    fn remeasure_for_kind(&self, kind: DisclosureKind, raw_key: &str) {
        if kind.remeasure_by_prefix() {
            self.remeasure_row_by_prefix(raw_key);
        } else {
            self.remeasure_row_by_key(raw_key);
        }
    }

    fn toggle_animated_disclosure(
        &mut self,
        kind: DisclosureKind,
        key: &str,
        cx: &mut Context<Self>,
    ) {
        self.disclosures.animated.toggle(
            kind.encode(key),
            |this| &mut this.disclosures.animated,
            Self::on_disclosure_unmount,
            cx,
        );
    }

    fn open_animated_disclosure(&mut self, encoded_key: SharedString, cx: &mut Context<Self>) {
        self.disclosures.animated.open(
            encoded_key,
            |this| &mut this.disclosures.animated,
            Self::on_disclosure_unmount,
            cx,
        );
    }

    fn bump_and_remeasure_prefix(&mut self, key: &str) {
        self.row_cache.bump_rows_generation();
        self.remeasure_row_by_prefix(key);
    }

    fn on_disclosure_unmount(&mut self, namespaced_key: &SharedString, _cx: &mut Context<Self>) {
        self.row_cache.bump_rows_generation();

        if let Some((kind, raw_key)) = DisclosureKind::decode(namespaced_key.as_ref()) {
            self.remeasure_for_kind(kind, raw_key);
        } else {
            self.remeasure_row_by_prefix(namespaced_key.as_ref());
        }
    }

    pub(super) fn toggle_disclosure(
        &mut self,
        kind: DisclosureKind,
        key: SharedString,
        cx: &mut Context<Self>,
    ) {
        self.pause_tail_if_active();

        let opening = !self.disclosures.animated.is_kind_open(kind, key.as_ref());

        let focus_composer = match kind {
            DisclosureKind::SubagentGroup | DisclosureKind::SubagentCard => {
                !self.compact_subagent_mode
            }
            DisclosureKind::BackgroundTask => false,
            _ => true,
        };

        self.row_cache.bump_rows_generation();
        self.toggle_animated_disclosure(kind, key.as_ref(), cx);
        self.remeasure_for_kind(kind, key.as_ref());

        if opening {
            self.request_details_for_disclosure(kind, key.as_ref(), cx);
        }

        if focus_composer {
            cx.emit(ChatViewEvent::FocusComposer);
        }

        cx.notify();
    }

    fn request_details_for_disclosure(
        &mut self,
        kind: DisclosureKind,
        key: &str,
        cx: &mut Context<Self>,
    ) {
        if !matches!(
            kind,
            DisclosureKind::WorkGroup
                | DisclosureKind::SemanticGroup
                | DisclosureKind::ToolStep
                | DisclosureKind::DiffFooter
                | DisclosureKind::DiffFile
        ) {
            return;
        }

        let target_turn = self.resolve_turn_for_disclosure_key(key);
        let diffs_only = matches!(kind, DisclosureKind::DiffFooter | DisclosureKind::DiffFile);
        self.emit_detail_load_for_turn(target_turn, diffs_only, cx);
    }

    fn resolve_turn_for_disclosure_key(&self, key: &str) -> Option<u32> {
        if let Some(&idx) = self.row_cache.row_index_by_key.get(key)
            && let Some(row) = self.transcript.grouper.get(idx)
        {
            return row_turn(row.as_ref());
        }

        for row in self.transcript.grouper.rows() {
            let row_key = row.key();
            if key == row_key.as_ref() || key.starts_with(row_key.as_ref()) {
                return row_turn(row.as_ref());
            }
        }

        None
    }

    fn emit_detail_load_for_turn(
        &mut self,
        target_turn: Option<u32>,
        diffs_only: bool,
        cx: &mut Context<Self>,
    ) {
        const MAX_BATCH: usize = 32;

        let mut item_ids: Vec<TranscriptItemId> = Vec::new();

        for item in self.transcript.window.items() {
            if item_ids.len() >= MAX_BATCH {
                break;
            }

            let needs_fetch = match item {
                TranscriptItem::ToolCall(tool) => {
                    if let Some(turn) = target_turn
                        && tool.turn != turn
                    {
                        false
                    } else if diffs_only {
                        tool.diffs
                            .as_ref()
                            .is_some_and(|list| list.iter().any(|d| d.detail_omitted))
                    } else {
                        tool.input_omitted
                            || tool.output_omitted
                            || tool
                                .diffs
                                .as_ref()
                                .is_some_and(|list| list.iter().any(|d| d.detail_omitted))
                    }
                }
                TranscriptItem::Thought(thought) if !diffs_only => {
                    thought.text_omitted && target_turn.is_none_or(|turn| thought.turn == turn)
                }
                _ => false,
            };

            if needs_fetch
                && self
                    .disclosures
                    .in_flight_detail_loads
                    .insert(item.id().clone())
            {
                item_ids.push(item.id().clone());
            }
        }

        if !item_ids.is_empty() {
            cx.emit(ChatViewEvent::LoadItemDetails {
                chat_id: self.chat_id.clone(),
                subagent_id: self.transcript.window.stream().subagent_id().cloned(),
                item_ids,
            });
        }
    }

    /// Merges lazily fetched L2 composer metadata into the view's active `ViewSlots` without
    /// perturbing transcript items or forcing a transcript redraw.
    pub fn apply_composer_meta(
        &mut self,
        config_options: Vec<ChatConfigOption>,
        commands: Vec<SlashCommand>,
        hash: Option<String>,
    ) {
        let slots = self.transcript.window.slots_mut();
        slots.config_options = config_options;
        slots.commands = commands;

        if hash.is_some() {
            slots.composer_meta_hash = hash;
        }

        slots.composer_meta_omitted = false;
    }

    pub(super) fn request_item_text_load(
        &mut self,
        item_id: TranscriptItemId,
        cx: &mut Context<Self>,
    ) {
        if !self
            .disclosures
            .in_flight_detail_loads
            .insert(item_id.clone())
        {
            return;
        }

        cx.emit(ChatViewEvent::LoadItemDetails {
            chat_id: self.chat_id.clone(),
            subagent_id: self.transcript.window.stream().subagent_id().cloned(),
            item_ids: vec![item_id],
        });

        cx.notify();
    }

    /// Merges loaded L2 details into matching L1-compacted transcript items and updates only
    /// affected rows in place.
    pub fn apply_loaded_item_details(
        &mut self,
        requested_ids: &[TranscriptItemId],
        details: Vec<LoadedItemDetail>,
        cx: &mut Context<Self>,
    ) {
        let mut cleared_any = false;

        for id in requested_ids {
            if self.disclosures.in_flight_detail_loads.remove(id) {
                cleared_any = true;
            }
        }

        if details.is_empty() {
            if cleared_any {
                cx.notify();
            }
            return;
        }

        let mut modified_indices: Vec<usize> = Vec::new();
        let items = self.transcript.window.items_mut();

        for detail in details {
            let Some((idx, item)) = items
                .iter_mut()
                .enumerate()
                .find(|(_, entry)| entry.id() == &detail.item_id)
            else {
                continue;
            };

            let mut item_changed = false;

            match item {
                TranscriptItem::ToolCall(arc) => {
                    let tool = Arc::make_mut(arc);

                    if let Some(input_text) = detail.input_text {
                        tool.input_text = Some(input_text);
                        tool.input_omitted = false;
                        item_changed = true;
                    }

                    if let Some(output_text) = detail.output_text {
                        tool.output_text = Some(output_text);
                        tool.output_omitted = false;
                        item_changed = true;
                    }

                    if let Some(diffs) = detail.diffs {
                        tool.diffs = Some(diffs);
                        item_changed = true;
                    }
                }
                TranscriptItem::Thought(thought) => {
                    if let Some(text) = detail.thought_text {
                        thought.text = text;
                        thought.text_omitted = false;
                        item_changed = true;
                    }
                }
                TranscriptItem::UserMessage(msg) => {
                    if let Some(text) = detail.text {
                        msg.text = text;
                        msg.text_omitted = false;
                        item_changed = true;
                    }
                }
                TranscriptItem::AssistantMessage(msg) => {
                    if let Some(text) = detail.text {
                        msg.text = text;
                        msg.text_omitted = false;
                        item_changed = true;
                    }
                }
                _ => {}
            }

            if item_changed {
                modified_indices.push(idx);
            }
        }

        if modified_indices.is_empty() {
            return;
        }

        for idx in modified_indices {
            let next_version = self.transcript.alloc_item_version();
            if let Some(slot) = self.transcript.item_versions.get_mut(idx) {
                *slot = next_version;
            }
        }

        let update = self.reconcile_rows_and_schedule(false, cx);
        self.apply_list_update(update, false);
        self.row_cache.bump_rows_generation();
        cx.notify();
    }

    pub(super) fn toggle_key_set(
        &mut self,
        key: SharedString,
        accessor: fn(&mut Self) -> &mut HashSet<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.pause_tail_if_active();
        let set = accessor(self);

        if !set.remove(&key) {
            set.insert(key.clone());
        }

        self.bump_and_remeasure_prefix(&key);
        cx.emit(ChatViewEvent::FocusComposer);
        cx.notify();
    }

    pub fn toggle_work_group(&mut self, key: SharedString, cx: &mut Context<Self>) {
        self.toggle_disclosure(DisclosureKind::WorkGroup, key, cx);
    }

    fn open_disclosure_immediately_if_closed(&mut self, kind: DisclosureKind, key: &str) -> bool {
        if !self.disclosures.animated.is_kind_open(kind, key) {
            self.disclosures.animated.open_immediately(kind.encode(key));
            true
        } else {
            false
        }
    }

    /// Opens a `WorkGroup` and/or its inner `semantic_group` immediately for in-chat Find without
    /// stealing keyboard focus from `FindBar` or playing an enter spring that shifts target bounds.
    pub(super) fn open_work_group_for_find(
        &mut self,
        row_key: &SharedString,
        work_key: Option<&SharedString>,
        semantic_group_id: Option<&SharedString>,
    ) -> bool {
        let mut changed = false;

        if let Some(key) = work_key {
            changed |= self.open_disclosure_immediately_if_closed(DisclosureKind::WorkGroup, key);
        }
        if let Some(group_id) = semantic_group_id {
            changed |=
                self.open_disclosure_immediately_if_closed(DisclosureKind::SemanticGroup, group_id);
        }

        if changed {
            self.pause_tail_if_active();
            self.row_cache.bump_rows_generation();
            self.remeasure_row_by_key(row_key);
        }

        changed
    }

    pub fn toggle_semantic_group(&mut self, group_id: SharedString, cx: &mut Context<Self>) {
        self.toggle_disclosure(DisclosureKind::SemanticGroup, group_id, cx);
    }

    pub fn toggle_tool_step(&mut self, step_id: SharedString, cx: &mut Context<Self>) {
        self.toggle_disclosure(DisclosureKind::ToolStep, step_id, cx);
    }

    pub fn toggle_subagent_group(&mut self, key: SharedString, cx: &mut Context<Self>) {
        self.toggle_disclosure(DisclosureKind::SubagentGroup, key, cx);
    }

    pub fn toggle_subagent_card(&mut self, card_key: SharedString, cx: &mut Context<Self>) {
        self.toggle_disclosure(DisclosureKind::SubagentCard, card_key, cx);
    }

    pub fn toggle_background_task_entry(
        &mut self,
        entry_key: SharedString,
        row_key: SharedString,
        task_id: BackgroundTaskId,
        needs_lazy_load: bool,
        cx: &mut Context<Self>,
    ) {
        self.pause_tail_if_active();

        let opening = !self
            .disclosures
            .animated
            .is_kind_open(DisclosureKind::BackgroundTask, entry_key.as_ref());

        self.row_cache.bump_rows_generation();
        self.toggle_animated_disclosure(DisclosureKind::BackgroundTask, entry_key.as_ref(), cx);
        self.remeasure_row_by_key(row_key.as_ref());

        if opening && needs_lazy_load {
            let is_active = self
                .transcript
                .window
                .items()
                .iter()
                .rev()
                .find_map(|item| match item {
                    TranscriptItem::BackgroundTask(task) if task.task_id == task_id => {
                        Some(task.status.is_active())
                    }
                    _ => None,
                })
                .unwrap_or(false);

            // Re-opening a running task evicts any previous snapshot so fresh log tail loads.
            if is_active
                && matches!(
                    self.disclosures.bg_task_outputs.get(&task_id),
                    Some(BackgroundTaskOutputState::Loaded(_))
                )
            {
                self.disclosures.bg_task_outputs.remove(&task_id);
            }

            if !self.disclosures.bg_task_outputs.contains_key(&task_id) {
                self.disclosures
                    .bg_task_outputs
                    .insert(task_id.clone(), BackgroundTaskOutputState::Loading);
                cx.emit(ChatViewEvent::LoadBackgroundTaskOutput {
                    chat_id: self.chat_id.clone(),
                    task_id,
                });
            }
        }

        cx.notify();
    }

    /// Invalidates cached inline output for updated background tasks (or all tasks on snapshot
    /// replacement) and immediately re-triggers lazy loading for any currently expanded task while
    /// the window is visible. When the window is hidden, eviction still occurs so returning to the
    /// window triggers a single fresh load without background I/O while hidden.
    pub(super) fn refresh_background_task_outputs(
        &mut self,
        updated_ids: Option<&[BackgroundTaskId]>,
        cx: &mut Context<Self>,
    ) {
        match updated_ids {
            Some([]) => return,
            Some(ids) => {
                for task_id in ids {
                    self.disclosures.bg_task_outputs.remove(task_id);
                }
            }
            None => {
                self.disclosures.bg_task_outputs.clear();
                self.disclosures.in_flight_detail_loads.clear();
            }
        }

        if self.stream.window_visible {
            self.reload_open_background_task_outputs(updated_ids, cx);
        }
    }

    /// Re-triggers lazy loading for any currently expanded background task whose cached output
    /// is missing (for example after invalidation while hidden or on snapshot replacement).
    pub(super) fn reload_open_background_task_outputs(
        &mut self,
        filter_ids: Option<&[BackgroundTaskId]>,
        cx: &mut Context<Self>,
    ) {
        if self.disclosures.animated.is_empty() {
            return;
        }

        let bt_prefix = DisclosureKind::BackgroundTask.prefix();
        let mut open_item_ids: FxHashSet<&str> = FxHashSet::default();

        for encoded in self.disclosures.animated.open_keys() {
            if let Some(raw_key) = encoded.strip_prefix(bt_prefix)
                && let Some((_, item_id)) = raw_key.rsplit_once("::")
            {
                open_item_ids.insert(item_id);
            }
        }

        if open_item_ids.is_empty() {
            return;
        }

        let mut reload_ids: Vec<BackgroundTaskId> = Vec::new();

        for item in self.transcript.window.items() {
            let TranscriptItem::BackgroundTask(task) = item else {
                continue;
            };

            if !open_item_ids.contains(task.id.as_str()) {
                continue;
            }
            if let Some(ids) = filter_ids
                && !ids.contains(&task.task_id)
            {
                continue;
            }
            if self.disclosures.bg_task_outputs.contains_key(&task.task_id) {
                continue;
            }
            if !background_task_needs_lazy_load(
                task.output_file.as_deref(),
                task.output_preview.as_deref(),
            ) {
                continue;
            }
            if !reload_ids.contains(&task.task_id) {
                reload_ids.push(task.task_id.clone());
            }
        }

        for task_id in reload_ids {
            self.disclosures
                .bg_task_outputs
                .insert(task_id.clone(), BackgroundTaskOutputState::Loading);
            cx.emit(ChatViewEvent::LoadBackgroundTaskOutput {
                chat_id: self.chat_id.clone(),
                task_id,
            });
        }
    }

    pub(super) fn bg_task_output_entry_bytes(state: &BackgroundTaskOutputState) -> usize {
        let text_len = match state {
            BackgroundTaskOutputState::Loading => 0,
            BackgroundTaskOutputState::Loaded(pre) => pre.estimated_bytes(),
        };

        size_of::<(BackgroundTaskId, BackgroundTaskOutputState)>() + text_len
    }

    /// Stores asynchronously loaded and pre-sliced background task output for inline rows.
    pub fn set_background_task_output(
        &mut self,
        task_id: BackgroundTaskId,
        output: Option<PreformattedInlineOutput>,
        cx: &mut Context<Self>,
    ) {
        let outputs = &mut self.disclosures.bg_task_outputs;

        let changed = if let Some(preformatted) = output {
            if matches!(
                outputs.get(&task_id),
                Some(BackgroundTaskOutputState::Loaded(existing)) if existing == &preformatted
            ) {
                false
            } else {
                const MAX_BG_TASK_OUTPUT_CACHE: usize = 64;

                if !outputs.contains_key(&task_id)
                    && outputs.len() >= MAX_BG_TASK_OUTPUT_CACHE
                    && let Some(evict_id) = outputs.keys().next().cloned()
                {
                    outputs.remove(&evict_id);
                }

                outputs.insert(
                    task_id.clone(),
                    BackgroundTaskOutputState::Loaded(preformatted),
                );

                true
            }
        } else if matches!(
            outputs.get(&task_id),
            Some(BackgroundTaskOutputState::Loading)
        ) {
            outputs.remove(&task_id);
            true
        } else {
            false
        };

        if !changed {
            return;
        }

        self.row_cache.bump_rows_generation();

        let affected_keys: Vec<SharedString> = self
            .transcript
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
        self.toggle_disclosure(DisclosureKind::DiffFooter, key, cx);
    }

    pub fn review_diff_footer(&mut self, key: SharedString, cx: &mut Context<Self>) {
        self.pause_tail_if_active();

        let footer_was_open = self
            .disclosures
            .animated
            .is_kind_open(DisclosureKind::DiffFooter, key.as_ref());

        self.open_animated_disclosure(DisclosureKind::DiffFooter.encode(key.as_ref()), cx);

        let file_count = self
            .row_cache
            .row_index_by_key
            .get(&key)
            .and_then(|&idx| self.transcript.grouper.get(idx))
            .and_then(|row| match row.as_ref() {
                PreparedRow::TurnFooter(footer) => Some(footer.diff_files.len()),
                _ => None,
            })
            .unwrap_or(0);

        let visible_limit = if self.disclosures.markdown_view_toggles.contains(&key) {
            file_count
        } else {
            file_count.min(INITIAL_VISIBLE_DIFF_FILES)
        };

        for file_idx in 0..visible_limit {
            let file_key = DisclosureKind::DiffFile.encode(&format!("{key}-file-{file_idx}"));

            if footer_was_open {
                self.open_animated_disclosure(file_key, cx);
            } else {
                self.disclosures.animated.open_immediately(file_key);
            }
        }

        self.remeasure_row_by_key(key.as_ref());
        self.request_details_for_disclosure(DisclosureKind::DiffFooter, key.as_ref(), cx);
        cx.emit(ChatViewEvent::FocusComposer);
        cx.notify();
    }

    pub fn show_all_diff_files(&mut self, key: SharedString, cx: &mut Context<Self>) {
        self.pause_tail_if_active();

        if self.disclosures.markdown_view_toggles.insert(key.clone()) {
            self.remeasure_row_by_key(&key);
            cx.notify();
        }

        cx.emit(ChatViewEvent::FocusComposer);
    }

    pub fn toggle_diff_body(&mut self, card_key: SharedString, cx: &mut Context<Self>) {
        let toggle_key = diff_body_toggle_key(card_key.as_ref());
        let opening = !self.disclosures.markdown_view_toggles.contains(&toggle_key);
        self.toggle_markdown_view(toggle_key, cx);

        if opening {
            self.request_details_for_disclosure(DisclosureKind::DiffFile, card_key.as_ref(), cx);
        }
    }

    pub(super) fn toggle_markdown_view(&mut self, block_key: SharedString, cx: &mut Context<Self>) {
        self.toggle_key_set(
            block_key,
            |this| &mut this.disclosures.markdown_view_toggles,
            cx,
        );
    }

    /// Handles manual Open / Close / Reload actions for both built-in `html_render` cards and
    /// Markdown ```` ```html ```` fenced code blocks.
    pub(super) fn handle_html_preview_action(
        &mut self,
        action: HtmlPreviewAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_pending_drag(cx);
        let owner_id = cx.entity_id();

        match action {
            HtmlPreviewAction::Open { key, source } => {
                // Guard against duplicate clicks while the preview is already loading or mounted;
                // still allow Retry clicks when the existing frame is `Failed` or `Unavailable`.
                if self.disclosures.markdown_view_toggles.contains(&key)
                    && let Some(existing) = peek_html_frame(owner_id, &key, cx)
                    && matches!(
                        existing.phase,
                        HtmlFramePhase::Loading | HtmlFramePhase::Ready(_)
                    )
                {
                    return;
                }

                self.pause_tail_if_active();
                self.disclosures.markdown_view_toggles.insert(key.clone());
                self.bump_and_remeasure_prefix(&key);

                open_html_preview(
                    owner_id,
                    self.chat_id.clone(),
                    key,
                    source,
                    self.html_loader.clone(),
                    cx.weak_entity(),
                    window.window_handle(),
                    cx,
                );

                cx.notify();
            }
            HtmlPreviewAction::Close { key } => {
                let removed_toggle = self.disclosures.markdown_view_toggles.remove(&key);
                let removed_frame = close_html_preview(owner_id, &key, cx);

                if !removed_toggle && !removed_frame {
                    return;
                }

                self.pause_tail_if_active();
                self.bump_and_remeasure_prefix(&key);
                cx.notify();
            }
            HtmlPreviewAction::Reload { key } => reload_html_preview(owner_id, &key, cx),
        }
    }

    pub(crate) fn remeasure_html_preview_row(
        &mut self,
        instance_key: &SharedString,
        cx: &mut Context<Self>,
    ) {
        self.bump_and_remeasure_prefix(instance_key.as_ref());
        cx.notify();
    }

    pub(crate) fn on_html_preview_evicted(
        &mut self,
        instance_key: &SharedString,
        cx: &mut Context<Self>,
    ) {
        if self.disclosures.markdown_view_toggles.remove(instance_key) {
            self.bump_and_remeasure_prefix(instance_key.as_ref());
            cx.notify();
        }
    }

    pub(super) fn set_table_col_widths(
        &mut self,
        table_key: SharedString,
        next: Option<TableColWidths>,
        cx: &mut Context<Self>,
    ) {
        if self.disclosures.table_col_widths.get(&table_key) == next.as_ref() {
            return;
        }

        self.pause_tail_if_active();

        match next {
            Some(widths) => {
                self.disclosures
                    .table_col_widths
                    .insert(table_key.clone(), widths);
            }
            None => {
                self.disclosures.table_col_widths.remove(&table_key);
            }
        }

        self.selection.menu_open = false;
        self.selection.popup_menu = None;
        self.bump_and_remeasure_prefix(&table_key);
        cx.notify();
    }

    pub(super) fn apply_list_update(&self, update: GrouperUpdate, force_reset: bool) {
        if force_reset {
            self.list_state.reset(self.transcript.grouper.len());
            return;
        }

        match update {
            GrouperUpdate::NoChange => {}
            GrouperUpdate::Remeasure(range) if !range.is_empty() => {
                self.list_state.remeasure_items(range);
            }
            GrouperUpdate::Remeasure(_) => {}
            GrouperUpdate::Splice {
                old_range,
                new_count,
            } => {
                self.list_state.splice(old_range, new_count);
            }
        }
    }

    pub(super) fn remeasure_row_by_key(&self, key: &str) {
        if let Some(&pos) = self.row_cache.row_index_by_key.get(key) {
            self.remeasure_row_at(pos);
        }
    }

    pub(super) fn remeasure_row_by_prefix(&self, derived_key: &str) {
        let fast_base = derived_key
            .rsplit_once("::")
            .map(|(base, _)| base)
            .or_else(|| derived_key.strip_suffix("-user-expand"))
            .or_else(|| derived_key.rsplit_once("-code-").map(|(base, _)| base))
            .or_else(|| derived_key.rsplit_once("-table-").map(|(base, _)| base))
            .or_else(|| {
                derived_key
                    .rsplit_once("-md-html-")
                    .or_else(|| derived_key.rsplit_once("-html-"))
                    .map(|(base, _)| base)
            });

        if let Some(pos) = fast_base
            .and_then(|base| self.row_cache.row_index_by_key.get(base).copied())
            .or_else(|| {
                self.transcript.grouper.rows().iter().position(|row| {
                    let row_key = row.key().as_ref();
                    derived_key == row_key
                        || derived_key
                            .strip_prefix(row_key)
                            .is_some_and(|rest| rest.starts_with('-') || rest.starts_with("::"))
                })
            })
        {
            self.remeasure_row_at(pos);
        }
    }
}

fn row_turn(row: &PreparedRow) -> Option<u32> {
    match row {
        PreparedRow::UserMessage(r) => Some(r.turn),
        PreparedRow::AssistantMarkdown(r) => Some(r.turn),
        PreparedRow::WorkGroup(r) => Some(r.turn),
        PreparedRow::TurnFooter(r) => Some(r.turn),
        PreparedRow::TurnInterrupted(r) => Some(r.turn),
        PreparedRow::Notice(r) => Some(r.turn),
        PreparedRow::QuestionAnswer(r) => Some(r.turn),
        PreparedRow::SubagentGroup(r) => Some(r.turn),
        PreparedRow::BackgroundTaskGroup(r) => Some(r.turn),
        _ => None,
    }
}
