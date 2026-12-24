//! Collapsible disclosure toggles, background task output caching, and targeted row remeasurement.

use std::collections::HashSet;
use std::mem::size_of;
use std::ops::Range;

use gpui::{Context, SharedString, Window};
use nmd_base::id::BackgroundTaskId;
use nmd_ui::AnimatedDisclosureSet;

use super::{ChatView, ChatViewEvent};
use crate::background_task_card::{BackgroundTaskOutputState, PreformattedInlineOutput};
use crate::diff_card::diff_body_toggle_key;
use crate::diff_summary::INITIAL_VISIBLE_DIFF_FILES;
use crate::grouper::{GrouperUpdate, PreparedRow};
use crate::html_frame::{
    HtmlFramePhase, HtmlPreviewAction, close_html_preview, open_html_preview, peek_html_frame,
    reload_html_preview,
};
use crate::markdown::TableColWidths;

impl ChatView {
    pub(super) fn toggle_disclosure_entry(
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

    pub(super) fn toggle_key_set(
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

    /// Opens a `WorkGroup` and/or its inner `semantic_group` immediately for in-chat Find without
    /// stealing keyboard focus from `FindBar` or playing an enter spring that shifts target bounds.
    pub(super) fn open_work_group_for_find(
        &mut self,
        row_key: &SharedString,
        work_key: Option<&SharedString>,
        semantic_group_id: Option<&SharedString>,
    ) -> bool {
        let mut changed = false;

        if let Some(key) = work_key
            && !self.expanded_work_groups.is_open(key)
        {
            self.expanded_work_groups.open_immediately(key.clone());

            changed = true;
        }

        if let Some(group_id) = semantic_group_id
            && !self.semantic_groups.is_open(group_id)
        {
            self.semantic_groups.open_immediately(group_id.clone());

            changed = true;
        }

        if changed {
            if self.is_turn_active() {
                self.list_state.pause_following_tail();
            }

            self.rows_generation = self.rows_generation.wrapping_add(1);

            self.remeasure_row_by_key(row_key);
        }

        changed
    }

    pub(super) fn toggle_plan_chip(&mut self, key: SharedString, cx: &mut Context<Self>) {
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

        if opening && needs_lazy_load && !self.bg_task_outputs.contains_key(&task_id) {
            self.insert_bg_task_output(task_id.clone(), BackgroundTaskOutputState::Loading);

            cx.emit(ChatViewEvent::LoadBackgroundTaskOutput {
                chat_id: self.chat_id.clone(),
                task_id,
            });
        }

        cx.notify();
    }

    pub(super) fn bg_task_output_entry_bytes(state: &BackgroundTaskOutputState) -> usize {
        let text_len = match state {
            BackgroundTaskOutputState::Loading => 0,
            BackgroundTaskOutputState::Loaded(pre) => pre.estimated_bytes(),
        };

        size_of::<(BackgroundTaskId, BackgroundTaskOutputState)>() + text_len
    }

    fn insert_bg_task_output(
        &mut self,
        task_id: BackgroundTaskId,
        state: BackgroundTaskOutputState,
    ) {
        let next_bytes = Self::bg_task_output_entry_bytes(&state);

        if let Some(prev) = self.bg_task_outputs.insert(task_id, state) {
            self.cached_bg_task_outputs_bytes = self
                .cached_bg_task_outputs_bytes
                .saturating_sub(Self::bg_task_output_entry_bytes(&prev));
        }

        self.cached_bg_task_outputs_bytes =
            self.cached_bg_task_outputs_bytes.saturating_add(next_bytes);
    }

    fn remove_bg_task_output(&mut self, task_id: &BackgroundTaskId) {
        if let Some(prev) = self.bg_task_outputs.remove(task_id) {
            self.cached_bg_task_outputs_bytes = self
                .cached_bg_task_outputs_bytes
                .saturating_sub(Self::bg_task_output_entry_bytes(&prev));
        }
    }

    /// Stores asynchronously loaded and pre-sliced background task output for inline rows.
    pub fn set_background_task_output(
        &mut self,
        task_id: BackgroundTaskId,
        output: Option<PreformattedInlineOutput>,
        cx: &mut Context<Self>,
    ) {
        if let Some(preformatted) = output {
            const MAX_BG_TASK_OUTPUT_CACHE: usize = 64;

            if !self.bg_task_outputs.contains_key(&task_id)
                && self.bg_task_outputs.len() >= MAX_BG_TASK_OUTPUT_CACHE
                && let Some(evict_id) = self.bg_task_outputs.keys().next().cloned()
            {
                self.remove_bg_task_output(&evict_id);
            }

            self.insert_bg_task_output(
                task_id.clone(),
                BackgroundTaskOutputState::Loaded(preformatted),
            );
        } else if matches!(
            self.bg_task_outputs.get(&task_id),
            Some(BackgroundTaskOutputState::Loading)
        ) {
            self.remove_bg_task_output(&task_id);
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

    pub(super) fn toggle_diff_file(&mut self, file_key: SharedString, cx: &mut Context<Self>) {
        self.toggle_disclosure_entry(
            file_key,
            |this| &mut this.expanded_diff_files,
            true,
            true,
            cx,
        );
    }

    pub fn toggle_diff_body(&mut self, card_key: SharedString, cx: &mut Context<Self>) {
        self.toggle_markdown_view(diff_body_toggle_key(card_key.as_ref()), cx);
    }

    pub(super) fn toggle_code_block(&mut self, block_key: SharedString, cx: &mut Context<Self>) {
        self.toggle_key_set(block_key, |this| &mut this.expanded_code_blocks, cx);
    }

    pub(super) fn toggle_markdown_view(&mut self, block_key: SharedString, cx: &mut Context<Self>) {
        self.toggle_key_set(block_key, |this| &mut this.markdown_view_toggles, cx);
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
                if self.markdown_view_toggles.contains(&key)
                    && let Some(existing) = peek_html_frame(owner_id, &key, cx)
                    && matches!(
                        existing.phase,
                        HtmlFramePhase::Loading | HtmlFramePhase::Ready(_)
                    )
                {
                    return;
                }

                if self.is_turn_active() {
                    self.list_state.pause_following_tail();
                }

                self.markdown_view_toggles.insert(key.clone());

                self.rows_generation = self.rows_generation.wrapping_add(1);

                self.remeasure_row_by_prefix(&key);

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
                let removed_toggle = self.markdown_view_toggles.remove(&key);
                let removed_frame = close_html_preview(owner_id, &key, cx);

                if !removed_toggle && !removed_frame {
                    return;
                }

                if self.is_turn_active() {
                    self.list_state.pause_following_tail();
                }

                self.rows_generation = self.rows_generation.wrapping_add(1);

                self.remeasure_row_by_prefix(&key);

                cx.notify();
            }
            HtmlPreviewAction::Reload { key } => {
                reload_html_preview(owner_id, &key, cx);
            }
        }
    }

    pub(crate) fn remeasure_html_preview_row(
        &mut self,
        instance_key: &SharedString,
        cx: &mut Context<Self>,
    ) {
        self.rows_generation = self.rows_generation.wrapping_add(1);

        self.remeasure_row_by_prefix(instance_key.as_ref());

        cx.notify();
    }

    pub(crate) fn on_html_preview_evicted(
        &mut self,
        instance_key: &SharedString,
        cx: &mut Context<Self>,
    ) {
        if self.markdown_view_toggles.remove(instance_key) {
            self.rows_generation = self.rows_generation.wrapping_add(1);

            self.remeasure_row_by_prefix(instance_key.as_ref());

            cx.notify();
        }
    }

    pub(super) fn set_table_col_widths(
        &mut self,
        table_key: SharedString,
        next: Option<TableColWidths>,
        cx: &mut Context<Self>,
    ) {
        if self.table_col_widths.get(&table_key) == next.as_ref() {
            return;
        }

        if self.is_turn_active() {
            self.list_state.pause_following_tail();
        }

        match next {
            Some(widths) => {
                self.table_col_widths.insert(table_key.clone(), widths);
            }
            None => {
                self.table_col_widths.remove(&table_key);
            }
        }

        self.selection_menu_open = false;
        self.popup_menu = None;
        self.rows_generation = self.rows_generation.wrapping_add(1);

        self.remeasure_row_by_prefix(&table_key);

        cx.notify();
    }

    pub(super) fn apply_list_update(&self, update: GrouperUpdate, force_reset: bool) {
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

    pub(super) fn remeasure_row_by_key(&self, key: &SharedString) {
        if let Some(&pos) = self.cached_row_index_by_key.get(key) {
            self.list_state.remeasure_items(Range {
                start: pos,
                end: pos + 1,
            });
        }
    }

    pub(super) fn remeasure_row_by_prefix(&self, derived_key: &str) {
        if let Some(base_key) = derived_key.strip_suffix("-user-expand")
            && let Some(&pos) = self.cached_row_index_by_key.get(base_key)
        {
            self.list_state.remeasure_items(Range {
                start: pos,
                end: pos + 1,
            });

            return;
        }

        if let Some((base_key, _)) = derived_key.rsplit_once("-table-")
            && let Some(&pos) = self.cached_row_index_by_key.get(base_key)
        {
            self.list_state.remeasure_items(Range {
                start: pos,
                end: pos + 1,
            });

            return;
        }

        if let Some((base_key, _)) = derived_key
            .rsplit_once("-md-html-")
            .or_else(|| derived_key.rsplit_once("-html-"))
            && let Some(&pos) = self.cached_row_index_by_key.get(base_key)
        {
            self.list_state.remeasure_items(Range {
                start: pos,
                end: pos + 1,
            });

            return;
        }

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
}
