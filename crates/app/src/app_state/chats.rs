//! Workspace chat selection, lifecycle mutations, external sync updates, and state notifications.

use std::collections::HashSet;

use anyhow::{Context as _, Result, bail};
use gpui::{Context, Task};
use nmd_base::FieldPatch;
use nmd_base::id::{ChatId, ProviderId, TerminalId, WorkspaceId};
use nmd_chat::agent_client::normalize_chat_title;
use nmd_i18n::tr;
use nmd_protocol::chat::{ChatPhase, StoredComposerDraft};
use nmd_protocol::workspace::{
    ChatLifecycle, ExternalChatSyncState, ExternalChatSyncStatus, WorkspaceType,
};
use nmd_storage::records::{ChatRecord, TerminalPlacement};

use super::models::{
    ActiveSurface, ChatActivitySummary, ChatSummary, DesktopUiStatePatch, TerminalSummary,
    WorkspaceTabRef, chat_tab_order_key, display_chat_title, partition_pinned_first,
    terminal_tab_order_key,
};
use super::{AppState, StateChange};
use crate::app_runtime::now_ms;
use crate::notifications::{
    DesktopNotification, DesktopNotificationType, PhaseNotificationInput,
    evaluate_phase_notification,
};
#[cfg(not(test))]
use crate::notifications::{dismiss_os_notification, submit_os_notification};

impl AppState {
    pub(super) fn persist_active_selection(&self, include_sidebar_layout: bool) {
        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: FieldPatch::from_option(self.active_workspace_id.clone()),
            active_chat_id: FieldPatch::from_option(self.active_chat_id.clone()),
            active_terminal_id: FieldPatch::from_option(self.active_terminal_id.clone()),
            collapsed_workspace_ids: include_sidebar_layout
                .then(|| self.collapsed_workspaces.clone()),
            workspace_tab_order: include_sidebar_layout.then(|| self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });
    }

    pub(super) fn apply_workspace_selection(&mut self, workspace_id: &WorkspaceId) -> bool {
        if !self.workspaces.iter().any(|ws| &ws.id == workspace_id) {
            return false;
        }

        let first_tab = self.workspace_tabs(workspace_id).into_iter().next();

        let (target_chat_id, target_terminal_id) = match first_tab {
            Some(WorkspaceTabRef::Chat(chat_id)) => (Some(chat_id), None),
            Some(WorkspaceTabRef::Terminal(term_id)) => (None, Some(term_id)),
            None => (None, None),
        };

        let same_target = self.active_surface == ActiveSurface::Workspace
            && self.active_workspace_id.as_ref() == Some(workspace_id)
            && self.active_chat_id == target_chat_id
            && self.active_terminal_id == target_terminal_id;

        if same_target {
            return target_chat_id.is_some() && self.clear_foreground_chat_unread();
        }

        self.active_workspace_id = Some(workspace_id.clone());
        self.active_surface = ActiveSurface::Workspace;
        self.active_chat_id = target_chat_id.clone();
        self.active_terminal_id = target_terminal_id;

        if let Some(chat_id) = target_chat_id {
            self.last_evicted_chat_id = self.background_views.touch(chat_id);

            self.clear_foreground_chat_unread();
        }

        self.nav_history.push(self.current_nav_target());
        self.persist_active_selection(false);

        true
    }

    pub fn select_workspace(&mut self, workspace_id: &WorkspaceId, cx: &mut Context<Self>) {
        if self.apply_workspace_selection(workspace_id) {
            self.notify_changed(StateChange::FEED, cx);
        }
    }

    pub fn select_chat(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        let Some(workspace_id) = self
            .chats
            .iter()
            .find(|chat| &chat.chat_id == chat_id)
            .map(|chat| chat.workspace_id.clone())
        else {
            return;
        };

        let same_target = self.active_surface == ActiveSurface::Workspace
            && self.active_chat_id.as_ref() == Some(chat_id)
            && self.active_terminal_id.is_none();

        if same_target {
            self.mark_chat_read(chat_id, cx);

            if self.pending_chat_jump.is_some() {
                self.notify_changed(StateChange::LAYOUT, cx);
            }

            return;
        }

        self.active_workspace_id = Some(workspace_id);
        self.active_chat_id = Some(chat_id.clone());
        self.active_terminal_id = None;
        self.active_surface = ActiveSurface::Workspace;
        self.last_evicted_chat_id = self.background_views.touch(chat_id.clone());

        if let Some(chat) = self.chats.iter_mut().find(|c| &c.chat_id == chat_id) {
            chat.activity.has_unread = false;
        }

        #[cfg(not(test))]
        dismiss_os_notification(chat_id);

        self.nav_history.push(self.current_nav_target());
        self.persist_active_selection(false);
        self.notify_changed(StateChange::FEED, cx);
    }

    pub fn create_chat(
        &mut self,
        workspace_id: Option<WorkspaceId>,
        provider_id: Option<ProviderId>,
        title: Option<String>,
        cx: &mut Context<Self>,
    ) -> Result<ChatSummary> {
        let workspace = workspace_id
            .as_ref()
            .and_then(|id| self.workspaces.iter().find(|ws| &ws.id == id))
            .or_else(|| {
                self.active_workspace()
                    .filter(|ws| ws.workspace_type == WorkspaceType::Standard)
            })
            .or_else(|| self.workspaces.first())
            .cloned()
            .context("add a workspace before creating a conversation")?;

        let provider = provider_id
            .as_ref()
            .and_then(|id| self.provider_by_id(id))
            .or_else(|| self.default_provider_for_workspace(&workspace))
            .cloned()
            .context("no provider configured")?;

        let record = self.runtime.create_local_chat(
            &workspace.id,
            &provider,
            workspace.root_path.clone(),
            title,
        );

        let mut summary = ChatSummary::from(record);

        summary.persisted = false;

        self.chats.insert(0, summary.clone());
        self.uncollapse_workspace(&workspace.id);
        self.prepend_workspace_tab_key(&workspace.id, chat_tab_order_key(&summary.chat_id));

        self.active_workspace_id = Some(workspace.id);
        self.active_chat_id = Some(summary.chat_id.clone());
        self.active_terminal_id = None;
        self.active_surface = ActiveSurface::Workspace;
        self.last_evicted_chat_id = self.background_views.touch(summary.chat_id.clone());

        self.nav_history.push(self.current_nav_target());
        self.persist_active_selection(true);
        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);

        Ok(summary)
    }

    fn is_chat_persisted(&self, chat_id: &ChatId) -> bool {
        self.chats
            .iter()
            .find(|chat| &chat.chat_id == chat_id)
            .is_none_or(|chat| chat.persisted)
    }

    /// Materializes a lazily created local chat record into SQLite before any persistence-requiring
    /// action (prompt submission, fork, side chat, bound terminal drawer, or archive).
    pub fn ensure_chat_persisted(&mut self, chat_id: &ChatId) -> bool {
        let Some(chat) = self.chats.iter_mut().find(|chat| &chat.chat_id == chat_id) else {
            return false;
        };

        if chat.persisted {
            return false;
        }

        chat.persisted = true;

        let record = chat.to_local_chat_record();

        self.runtime.persist_local_chat(record);

        true
    }

    pub fn has_open_chat(&self, chat_id: &ChatId) -> bool {
        self.chats.iter().any(|chat| &chat.chat_id == chat_id)
    }

    fn has_draft_owner(&self, chat_id: &ChatId) -> bool {
        self.has_open_chat(chat_id)
            || self
                .right_panels
                .values()
                .any(|panel| panel.side_chat(chat_id).is_some())
    }

    pub fn draft_for_chat(&self, chat_id: &ChatId) -> Option<&StoredComposerDraft> {
        self.drafts.get(chat_id)
    }

    /// Saves or clears a chat's persisted composer draft without advancing any GPUI revision
    /// counters or emitting store notifications (zero redraw overhead while typing).
    pub fn save_chat_draft(&mut self, chat_id: &ChatId, draft: StoredComposerDraft) {
        if !self.has_draft_owner(chat_id) {
            return;
        }

        let is_empty = draft.is_empty();

        let is_whitespace_only = draft.text.trim().is_empty()
            && draft.attachments.is_empty()
            && draft.references.is_empty();

        if is_empty {
            let had_cached = self.drafts.remove(chat_id).is_some();

            if had_cached || self.is_chat_persisted(chat_id) {
                self.runtime.delete_draft(chat_id);
            }

            return;
        }

        if !self.is_chat_persisted(chat_id) && is_whitespace_only {
            return;
        }

        if self.drafts.get(chat_id) == Some(&draft) {
            return;
        }

        if !self.is_chat_persisted(chat_id) {
            self.ensure_chat_persisted(chat_id);
        }

        self.drafts.insert(chat_id.clone(), draft.clone());
        self.runtime.save_draft(chat_id, draft);
    }

    /// Immediately clears any cached and persisted composer draft for `chat_id` without notifying
    /// GPUI observers.
    pub fn clear_chat_draft(&mut self, chat_id: &ChatId) {
        let had_cached = self.drafts.remove(chat_id).is_some();

        if had_cached || self.is_chat_persisted(chat_id) {
            self.runtime.delete_draft(chat_id);
        }
    }

    pub fn rename_chat(
        &mut self,
        chat_id: &ChatId,
        raw_title: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let Some(pos) = self.chats.iter().position(|chat| &chat.chat_id == chat_id) else {
            bail!("conversation not found");
        };

        let chat = &self.chats[pos];

        let custom = raw_title
            .map(normalize_chat_title)
            .filter(|title| !title.is_empty());

        if chat.has_custom_title.then_some(chat.title.as_str()) == custom.as_deref() {
            return Ok(());
        }

        let (live_effective_title, updated_at_ms) = if chat.persisted {
            self.runtime.rename_chat(chat_id, custom.as_deref())
        } else {
            self.runtime
                .apply_live_chat_custom_title(chat_id, custom.as_deref())
        };

        let slot = &mut self.chats[pos];

        slot.has_custom_title = custom.is_some();

        if let Some(custom_title) = custom {
            slot.title = custom_title;
        } else {
            let restored = live_effective_title
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| slot.auto_title.clone());

            slot.auto_title = restored.clone();
            slot.title = restored;
        }

        slot.updated_at_ms = updated_at_ms;

        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);

        Ok(())
    }

    pub fn fork_chat(
        &mut self,
        source_chat_id: &ChatId,
        cx: &mut Context<Self>,
    ) -> Task<Result<ChatSummary>> {
        self.fork_chat_from_turn(source_chat_id, None, cx)
    }

    pub fn fork_chat_from_turn(
        &mut self,
        source_chat_id: &ChatId,
        up_to_turn: Option<u32>,
        cx: &mut Context<Self>,
    ) -> Task<Result<ChatSummary>> {
        self.ensure_chat_persisted(source_chat_id);

        let fork_task = self
            .runtime
            .fork_local_chat(source_chat_id, None, up_to_turn, cx);

        cx.spawn(async move |this, cx| {
            let forked = fork_task.await?;

            this.update(cx, |this, cx| Ok(this.apply_forked_chat(forked, cx)))?
        })
    }

    pub(super) fn apply_forked_chat(
        &mut self,
        forked: ChatRecord,
        cx: &mut Context<Self>,
    ) -> ChatSummary {
        let summary = ChatSummary::from(forked);

        self.chats.insert(0, summary.clone());
        self.uncollapse_workspace(&summary.workspace_id);
        self.prepend_workspace_tab_key(&summary.workspace_id, chat_tab_order_key(&summary.chat_id));

        self.active_workspace_id = Some(summary.workspace_id.clone());
        self.active_chat_id = Some(summary.chat_id.clone());
        self.active_terminal_id = None;
        self.active_surface = ActiveSurface::Workspace;
        self.last_evicted_chat_id = self.background_views.touch(summary.chat_id.clone());

        self.nav_history.push(self.current_nav_target());

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: FieldPatch::Set(summary.workspace_id.clone()),
            active_chat_id: FieldPatch::Set(summary.chat_id.clone()),
            active_terminal_id: FieldPatch::Clear,
            collapsed_workspace_ids: Some(self.collapsed_workspaces.clone()),
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);

        summary
    }

    pub fn hibernate_chat(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        self.pending_warm_chats.remove(chat_id);

        nmd_chat_ui::release_chat_html_previews(chat_id, cx);

        if self.is_chat_persisted(chat_id) {
            self.runtime.hibernate_chat(chat_id, cx);
        } else {
            self.runtime.discard_unpersisted_chat(chat_id, cx);
        }

        self.background_views.remove(chat_id);

        let mut changed = false;

        if let Some(chat) = self.chats.iter_mut().find(|chat| &chat.chat_id == chat_id)
            && (!chat.hibernated || chat.phase != ChatPhase::Idle)
        {
            chat.hibernated = true;
            chat.phase = ChatPhase::Idle;
            changed = true;
        }

        // Hibernating a chat also hibernates its bound terminal drawer while preserving `open`.
        if self.hibernate_chat_drawer_inner(chat_id) {
            changed = true;
        }

        if changed {
            self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);
        }
    }

    pub fn resume_chat(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        self.resume_chat_inner(chat_id, false, cx);
    }

    fn resume_chat_inner(
        &mut self,
        chat_id: &ChatId,
        persist_tab_order: bool,
        cx: &mut Context<Self>,
    ) {
        let mut found = None;

        if let Some(chat) = self.chats.iter_mut().find(|chat| &chat.chat_id == chat_id) {
            chat.hibernated = false;

            found = Some((
                chat.workspace_id.clone(),
                chat.persisted,
                (!chat.persisted).then(|| (chat.provider_id.clone(), chat.to_local_chat_record())),
            ));
        }

        let Some((workspace_id, persisted, unpersisted_dormant)) = found else {
            return;
        };

        if let Some((provider_id, record)) = unpersisted_dormant {
            let provider = self
                .provider_by_id(&provider_id)
                .or_else(|| self.default_provider())
                .cloned();

            if let Some(provider) = provider {
                self.runtime.register_dormant_local_chat(record, &provider);
            }
        } else if persisted {
            self.runtime.mark_chat_resumed(chat_id);
            self.pending_warm_chats.insert(chat_id.clone());
            self.resume_chat_drawer_inner(chat_id);

            let bridge = self.runtime.clone();
            let target_chat_id = chat_id.clone();

            cx.spawn(async move |this, cx| {
                let Some((last_mode_id, last_model_id, last_thought_level)) =
                    bridge.chat_saved_options(&target_chat_id).await
                else {
                    return;
                };

                let _ = this.update(cx, |this, cx| {
                    if let Some(chat) = this
                        .chats
                        .iter_mut()
                        .find(|chat| chat.chat_id == target_chat_id)
                        && (chat.last_mode_id != last_mode_id
                            || chat.last_model_id != last_model_id
                            || chat.last_thought_level != last_thought_level)
                    {
                        chat.last_mode_id = last_mode_id;
                        chat.last_model_id = last_model_id;
                        chat.last_thought_level = last_thought_level;

                        this.notify_changed(
                            StateChange::CHATS_CATALOG.union(StateChange::FEED),
                            cx,
                        );
                    }
                });
            })
            .detach();
        }

        self.active_workspace_id = Some(workspace_id.clone());
        self.active_chat_id = Some(chat_id.clone());
        self.active_terminal_id = None;
        self.active_surface = ActiveSurface::Workspace;
        self.last_evicted_chat_id = self.background_views.touch(chat_id.clone());

        if let Some(chat) = self.chats.iter_mut().find(|c| &c.chat_id == chat_id) {
            chat.activity.has_unread = false;
        }

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: FieldPatch::Set(workspace_id),
            active_chat_id: FieldPatch::Set(chat_id.clone()),
            active_terminal_id: FieldPatch::Clear,
            workspace_tab_order: persist_tab_order.then(|| self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);
    }

    /// Resets a conversation in place inside the sidebar tab list, preserving tab order,
    /// provider, and any bound bottom terminal drawer (zero PTY restart).
    pub fn reset_chat(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) -> Result<ChatSummary> {
        let old_chat = self
            .chats
            .iter()
            .find(|chat| &chat.chat_id == chat_id)
            .cloned()
            .context("conversation not found")?;

        let provider = self
            .provider_by_id(&old_chat.provider_id)
            .or_else(|| self.default_provider())
            .cloned()
            .context("no provider configured")?;

        let old_unpersisted_tab_order =
            (!old_chat.persisted).then_some(old_chat.created_at_ms as i64);

        let record = self.runtime.reset_local_chat(
            chat_id,
            old_chat.workspace_id,
            old_chat.cwd,
            old_chat.last_mode_id,
            old_chat.last_model_id,
            old_chat.last_thought_level,
            old_unpersisted_tab_order,
            &provider,
            cx,
        );

        let mut summary = ChatSummary::from(record);

        summary.persisted = false;

        if let Some(pos) = self.chats.iter().position(|chat| &chat.chat_id == chat_id) {
            self.chats[pos] = summary.clone();
        } else {
            self.chats.insert(0, summary.clone());
        }

        // Preserve any bound bottom terminal drawer across `/new` and `/clear` resets.
        self.rebind_or_destroy_chat_drawers(chat_id, &summary.chat_id);

        nmd_chat_ui::release_chat_html_previews(chat_id, cx);

        self.replace_workspace_tab_key(
            &summary.workspace_id,
            &chat_tab_order_key(chat_id),
            chat_tab_order_key(&summary.chat_id),
        );

        self.background_views.remove(chat_id);
        self.drafts.remove(chat_id);
        self.nav_history.replace_chat(chat_id, &summary.chat_id);
        self.sync_workspace_tab_order_for(&summary.workspace_id);

        if self.active_chat_id.as_ref() == Some(chat_id)
            || (self.active_chat_id.is_none() && self.active_terminal_id.is_none())
        {
            self.active_workspace_id = Some(summary.workspace_id.clone());
            self.active_chat_id = Some(summary.chat_id.clone());
            self.active_terminal_id = None;
            self.active_surface = ActiveSurface::Workspace;
            self.last_evicted_chat_id = self.background_views.touch(summary.chat_id.clone());
        }

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: FieldPatch::from_option(self.active_workspace_id.clone()),
            active_chat_id: FieldPatch::from_option(self.active_chat_id.clone()),
            active_terminal_id: FieldPatch::from_option(self.active_terminal_id.clone()),
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);

        Ok(summary)
    }

    pub fn hibernate_workspace_chats(
        &mut self,
        workspace_id: &WorkspaceId,
        cx: &mut Context<Self>,
    ) -> usize {
        let target_ids: Vec<ChatId> = self
            .chats
            .iter()
            .filter(|chat| &chat.workspace_id == workspace_id && !chat.hibernated)
            .map(|chat| chat.chat_id.clone())
            .collect();

        let target_term_ids: Vec<TerminalId> = self
            .terminals
            .iter()
            .filter(|term| &term.workspace_id == workspace_id && !term.hibernated)
            .map(|term| term.id.clone())
            .collect();

        if target_ids.is_empty() && target_term_ids.is_empty() {
            return 0;
        }

        for chat_id in &target_ids {
            self.pending_warm_chats.remove(chat_id);

            nmd_chat_ui::release_chat_html_previews(chat_id, cx);

            if self.is_chat_persisted(chat_id) {
                self.runtime.hibernate_chat(chat_id, cx);
            } else {
                self.runtime.discard_unpersisted_chat(chat_id, cx);
            }

            self.background_views.remove(chat_id);

            if let Some(chat) = self.chats.iter_mut().find(|chat| &chat.chat_id == chat_id) {
                chat.hibernated = true;
                chat.phase = ChatPhase::Idle;
            }
        }

        let mut hibernated_tabs = target_ids.len();

        for term_id in &target_term_ids {
            let is_tab = self
                .terminals
                .iter()
                .find(|term| &term.id == term_id)
                .is_some_and(TerminalSummary::is_workspace_tab);

            self.hibernate_terminal_inner(term_id);

            if is_tab {
                hibernated_tabs += 1;
            }
        }

        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);

        hibernated_tabs
    }

    pub fn close_chat_tab(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) -> Result<()> {
        if self.is_chat_persisted(chat_id) {
            self.runtime.close_chat_tab(chat_id, cx);
        } else {
            self.runtime.discard_unpersisted_chat(chat_id, cx);
        }

        self.remove_open_chat_from_shell(chat_id, cx);

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: FieldPatch::from_option(self.active_workspace_id.clone()),
            active_chat_id: FieldPatch::from_option(self.active_chat_id.clone()),
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);

        Ok(())
    }

    pub fn close_workspace_tabs(
        &mut self,
        workspace_id: &WorkspaceId,
        cx: &mut Context<Self>,
    ) -> Result<usize> {
        let target_ids: Vec<ChatId> = self
            .chats
            .iter()
            .filter(|chat| &chat.workspace_id == workspace_id && !chat.pinned)
            .map(|chat| chat.chat_id.clone())
            .collect();

        let target_term_ids: Vec<TerminalId> = self
            .terminals
            .iter()
            .filter(|term| &term.workspace_id == workspace_id && term.is_workspace_tab())
            .map(|term| term.id.clone())
            .collect();

        if target_ids.is_empty() && target_term_ids.is_empty() {
            return Ok(0);
        }

        for chat_id in &target_ids {
            if self.is_chat_persisted(chat_id) {
                self.runtime.close_chat_tab(chat_id, cx);
            } else {
                self.runtime.discard_unpersisted_chat(chat_id, cx);
            }

            self.remove_open_chat_from_shell(chat_id, cx);
        }

        for term_id in &target_term_ids {
            self.remove_terminal_from_shell(term_id)?;
        }

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: FieldPatch::from_option(self.active_workspace_id.clone()),
            active_chat_id: FieldPatch::from_option(self.active_chat_id.clone()),
            active_terminal_id: FieldPatch::from_option(self.active_terminal_id.clone()),
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);

        Ok(target_ids.len() + target_term_ids.len())
    }

    pub fn set_chat_pinned(
        &mut self,
        chat_id: &ChatId,
        pinned: bool,
        cx: &mut Context<Self>,
    ) -> Result<bool> {
        let Some(chat_idx) = self.chats.iter().position(|chat| &chat.chat_id == chat_id) else {
            return Ok(false);
        };

        if self.chats[chat_idx].pinned == pinned {
            return Ok(false);
        }

        let now = now_ms();
        let workspace_id = self.chats[chat_idx].workspace_id.clone();
        let persisted = self.chats[chat_idx].persisted;

        self.chats[chat_idx].pinned = pinned;
        self.chats[chat_idx].updated_at_ms = now;

        self.sync_workspace_tab_order_for(&workspace_id);

        let key = chat_tab_order_key(chat_id);

        let pinned_other_count = self
            .chats
            .iter()
            .filter(|chat| {
                chat.workspace_id == workspace_id && &chat.chat_id != chat_id && chat.pinned
            })
            .count();

        if let Some(entries) = self.workspace_tab_order.get_mut(&workspace_id) {
            entries.retain(|item| item != &key);

            let insert_idx = pinned_other_count.min(entries.len());

            entries.insert(insert_idx, key);
        }

        self.sync_workspace_tab_order_for(&workspace_id);
        self.align_workspace_chats_with_tab_order(&workspace_id);

        if persisted {
            self.runtime.set_chat_pinned(chat_id, pinned, now);
        }

        self.persist_desktop_ui(DesktopUiStatePatch {
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_changed(StateChange::LAYOUT, cx);

        Ok(true)
    }

    pub fn archive_chat(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) -> Result<()> {
        self.ensure_chat_persisted(chat_id);
        self.runtime.archive_chat(chat_id, cx);
        self.remove_open_chat_from_shell(chat_id, cx);

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: FieldPatch::from_option(self.active_workspace_id.clone()),
            active_chat_id: FieldPatch::from_option(self.active_chat_id.clone()),
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);

        Ok(())
    }

    /// Activates an existing open chat or reopens a previously closed/archived conversation from SQLite.
    pub fn reopen_chat_from_history(
        &mut self,
        chat_id: &ChatId,
        cx: &mut Context<Self>,
    ) -> Task<Result<ChatSummary>> {
        self.reopen_chat_from_history_replacing_empty(chat_id, None, cx)
    }

    /// Reopens a saved conversation from history, replacing `replace_empty_chat_id` in place
    /// inside the tab bar when that source tab is an empty chat in the same workspace.
    pub fn reopen_chat_from_history_replacing_empty(
        &mut self,
        chat_id: &ChatId,
        replace_empty_chat_id: Option<&ChatId>,
        cx: &mut Context<Self>,
    ) -> Task<Result<ChatSummary>> {
        if let Some(existing) = self
            .chats
            .iter()
            .find(|chat| &chat.chat_id == chat_id)
            .cloned()
        {
            let candidate_replace = replace_empty_chat_id
                .filter(|src| {
                    self.can_replace_empty_chat(src, &existing.chat_id, &existing.workspace_id)
                })
                .cloned();

            if let Some(source_id) = candidate_replace {
                if !self.is_chat_persisted(&source_id) {
                    self.activate_existing_chat_discarding_empty(&existing, Some(&source_id), cx);

                    return Task::ready(Ok(existing));
                }

                let bridge = self.runtime.clone();
                let target_id = existing.chat_id.clone();

                return cx.spawn(async move |this, cx| {
                    let db_is_empty = bridge
                        .is_chat_empty_in_db(&source_id)
                        .await
                        .unwrap_or(false);

                    this.update(cx, |this, cx| {
                        let target = this
                            .chats
                            .iter()
                            .find(|chat| chat.chat_id == target_id)
                            .cloned()
                            .context("conversation not found")?;

                        let discard_id = db_is_empty.then_some(&source_id).filter(|src| {
                            this.can_replace_empty_chat(src, &target.chat_id, &target.workspace_id)
                        });

                        this.activate_existing_chat_discarding_empty(&target, discard_id, cx);

                        Ok(target)
                    })?
                });
            }

            self.activate_existing_chat_discarding_empty(&existing, None, cx);

            return Task::ready(Ok(existing));
        }

        let bridge = self.runtime.clone();
        let chat_id = chat_id.clone();

        let replace_source = replace_empty_chat_id
            .filter(|src| *src != &chat_id && self.has_open_chat(src))
            .cloned();

        let replace_source_persisted = replace_source
            .as_ref()
            .is_some_and(|src| self.is_chat_persisted(src));

        cx.spawn(async move |this, cx| {
            let db_empty_check = replace_source.as_ref().filter(|_| replace_source_persisted);

            let (record, db_checked_empty) = bridge
                .reopen_chat_tab_with_empty_check(&chat_id, db_empty_check)
                .await?;

            let record = record.context("conversation not found")?;

            let source_empty_in_db = if replace_source_persisted {
                db_checked_empty
            } else {
                replace_source.is_some()
            };

            this.update(cx, |this, cx| {
                let replace_id = replace_source.as_ref().filter(|src| {
                    source_empty_in_db
                        && this.can_replace_empty_chat(src, &record.chat_id, &record.workspace_id)
                });

                Ok(this.apply_reopened_chat(record, replace_id, cx))
            })?
        })
    }

    fn can_replace_empty_chat(
        &self,
        source_chat_id: &ChatId,
        target_chat_id: &ChatId,
        target_workspace_id: &WorkspaceId,
    ) -> bool {
        if source_chat_id == target_chat_id {
            return false;
        }

        let Some(source) = self
            .chats
            .iter()
            .find(|chat| &chat.chat_id == source_chat_id)
        else {
            return false;
        };

        if &source.workspace_id != target_workspace_id
            || source.has_content()
            || source.phase.is_working()
        {
            return false;
        }

        if self.runtime.chat_has_live_items(source_chat_id) {
            return false;
        }

        if self
            .drafts
            .get(source_chat_id)
            .is_some_and(|draft| !draft.is_empty())
        {
            return false;
        }

        if self
            .right_panels
            .get(source_chat_id)
            .is_some_and(|panel| !panel.side_chats.is_empty())
        {
            return false;
        }

        true
    }

    /// Cleans up runtime, SQLite, terminal drawers, and auxiliary shell maps for an empty chat
    /// that is being replaced or retired by `target_chat_id` without emitting notifications yet.
    fn retire_replaced_empty_chat(
        &mut self,
        source_chat_id: &ChatId,
        target_chat_id: &ChatId,
        source_persisted: bool,
        cx: &mut Context<Self>,
    ) {
        self.rebind_or_destroy_chat_drawers(source_chat_id, target_chat_id);

        if source_persisted {
            self.runtime.delete_chat_record(source_chat_id, cx);
        } else {
            self.runtime.discard_unpersisted_chat(source_chat_id, cx);
        }

        self.drafts.remove(source_chat_id);
        self.pending_warm_chats.remove(source_chat_id);
        self.external_sync_statuses.remove(source_chat_id);
        self.background_views.remove(source_chat_id);
        self.right_panels.remove(source_chat_id);

        self.nav_history
            .replace_chat(source_chat_id, target_chat_id);
    }

    /// Activates an already-open chat (resuming it if hibernated) and optionally retires an empty
    /// source tab in a single `persist_desktop_ui` + `notify_changed` cycle.
    fn activate_existing_chat_discarding_empty(
        &mut self,
        existing: &ChatSummary,
        discard_empty_chat_id: Option<&ChatId>,
        cx: &mut Context<Self>,
    ) {
        let Some(source_id) = discard_empty_chat_id else {
            if existing.hibernated {
                self.resume_chat(&existing.chat_id, cx);
            } else {
                self.select_chat(&existing.chat_id, cx);
            }

            return;
        };

        let source_meta = self
            .chats
            .iter()
            .find(|chat| &chat.chat_id == source_id)
            .map(|chat| (chat.workspace_id.clone(), chat.persisted));

        if let Some((source_ws, source_persisted)) = source_meta {
            self.retire_replaced_empty_chat(source_id, &existing.chat_id, source_persisted, cx);
            self.chats.retain(|chat| &chat.chat_id != source_id);
            self.sync_workspace_tab_order_for(&source_ws);
            self.align_workspace_chats_with_tab_order(&source_ws);
        }

        if existing.hibernated {
            self.resume_chat_inner(&existing.chat_id, true, cx);

            return;
        }

        self.active_workspace_id = Some(existing.workspace_id.clone());
        self.active_chat_id = Some(existing.chat_id.clone());
        self.active_terminal_id = None;
        self.active_surface = ActiveSurface::Workspace;
        self.last_evicted_chat_id = self.background_views.touch(existing.chat_id.clone());

        if let Some(chat) = self
            .chats
            .iter_mut()
            .find(|c| c.chat_id == existing.chat_id)
        {
            chat.activity.has_unread = false;
        }

        #[cfg(not(test))]
        dismiss_os_notification(&existing.chat_id);

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: FieldPatch::Set(existing.workspace_id.clone()),
            active_chat_id: FieldPatch::Set(existing.chat_id.clone()),
            active_terminal_id: FieldPatch::Clear,
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);
    }

    fn apply_reopened_chat(
        &mut self,
        record: ChatRecord,
        replace_empty_chat_id: Option<&ChatId>,
        cx: &mut Context<Self>,
    ) -> ChatSummary {
        if let Some(existing) = self
            .chats
            .iter()
            .find(|chat| chat.chat_id == record.chat_id)
            .cloned()
        {
            let discard_id = replace_empty_chat_id.filter(|src| {
                self.can_replace_empty_chat(src, &existing.chat_id, &existing.workspace_id)
            });

            self.activate_existing_chat_discarding_empty(&existing, discard_id, cx);

            return existing;
        }

        let summary = ChatSummary::from(record);

        let replaced_in_place = if let Some(source_id) = replace_empty_chat_id
            && let Some(pos) = self
                .chats
                .iter()
                .position(|chat| &chat.chat_id == source_id)
        {
            let source_persisted = self.chats[pos].persisted;

            self.retire_replaced_empty_chat(source_id, &summary.chat_id, source_persisted, cx);

            self.chats[pos] = summary.clone();

            self.uncollapse_workspace(&summary.workspace_id);

            self.replace_workspace_tab_key(
                &summary.workspace_id,
                &chat_tab_order_key(source_id),
                chat_tab_order_key(&summary.chat_id),
            );

            self.sync_workspace_tab_order_for(&summary.workspace_id);
            self.align_workspace_chats_with_tab_order(&summary.workspace_id);

            true
        } else {
            self.chats.insert(0, summary.clone());
            self.uncollapse_workspace(&summary.workspace_id);

            self.prepend_workspace_tab_key(
                &summary.workspace_id,
                chat_tab_order_key(&summary.chat_id),
            );

            false
        };

        self.active_workspace_id = Some(summary.workspace_id.clone());
        self.active_chat_id = Some(summary.chat_id.clone());
        self.active_terminal_id = None;
        self.active_surface = ActiveSurface::Workspace;
        self.last_evicted_chat_id = self.background_views.touch(summary.chat_id.clone());

        if !replaced_in_place {
            self.nav_history.push(self.current_nav_target());
        }

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: FieldPatch::Set(summary.workspace_id.clone()),
            active_chat_id: FieldPatch::Set(summary.chat_id.clone()),
            active_terminal_id: FieldPatch::Clear,
            collapsed_workspace_ids: Some(self.collapsed_workspaces.clone()),
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);

        summary
    }

    pub fn delete_chat(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) -> Result<()> {
        if self.is_chat_persisted(chat_id) {
            self.runtime.delete_chat_record(chat_id, cx);
        } else {
            self.runtime.discard_unpersisted_chat(chat_id, cx);
        }

        self.cleanup_right_panel_for_chat(chat_id);
        self.remove_open_chat_from_shell(chat_id, cx);

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: FieldPatch::from_option(self.active_workspace_id.clone()),
            active_chat_id: FieldPatch::from_option(self.active_chat_id.clone()),
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);

        Ok(())
    }

    #[cfg(test)]
    pub fn set_chat_external_update(
        &mut self,
        chat_id: &ChatId,
        has_update: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(chat) = self.chats.iter_mut().find(|chat| &chat.chat_id == chat_id) else {
            return;
        };

        if chat.has_external_update == has_update {
            return;
        }

        chat.has_external_update = has_update;

        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);
    }

    pub fn open_awake_chat_ids(&self) -> Vec<ChatId> {
        self.chats
            .iter()
            .filter(|chat| !chat.hibernated)
            .map(|chat| chat.chat_id.clone())
            .collect()
    }

    /// Merges background External Sync disk status checks into store state with diff guarding.
    pub fn apply_external_sync_statuses(
        &mut self,
        statuses: Vec<ExternalChatSyncStatus>,
        cx: &mut Context<Self>,
    ) {
        if !self.preferences.monitor_external_session_changes {
            return;
        }

        let mut changed = false;

        for status in statuses {
            let chat_id = status.chat_id.clone();
            let has_update = status.status == ExternalChatSyncState::Modified;

            let prev = self.external_sync_statuses.get(&chat_id);

            if prev != Some(&status) {
                self.external_sync_statuses.insert(chat_id.clone(), status);

                changed = true;
            }

            if let Some(chat) = self.chats.iter_mut().find(|chat| chat.chat_id == chat_id)
                && chat.has_external_update != has_update
            {
                chat.has_external_update = has_update;
                changed = true;
            }
        }

        if changed {
            self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);
        }
    }

    fn apply_clear_external_sync_modified_mut(&mut self, chat_id: &ChatId) -> bool {
        let mut changed = false;

        if let Some(status) = self.external_sync_statuses.get_mut(chat_id)
            && status.status == ExternalChatSyncState::Modified
        {
            status.status = ExternalChatSyncState::UpToDate;
            status.size_delta_bytes = Some(0);
            changed = true;
        }

        if let Some(chat) = self.chats.iter_mut().find(|chat| &chat.chat_id == chat_id)
            && chat.has_external_update
        {
            chat.has_external_update = false;
            changed = true;
        }

        changed
    }

    /// Clears a stale `Modified` external sync banner and sidebar dot when a local turn starts.
    pub fn clear_external_sync_modified(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        if self.apply_clear_external_sync_modified_mut(chat_id) {
            self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);
        }
    }

    /// Integrates open external chat records into the shell list and optionally activates one.
    pub fn integrate_imported_chats(
        &mut self,
        records: Vec<ChatRecord>,
        activate_chat_id: Option<&ChatId>,
        cx: &mut Context<Self>,
    ) {
        let open_records: Vec<ChatRecord> = records
            .into_iter()
            .filter(|record| record.lifecycle == ChatLifecycle::Open)
            .collect();

        if open_records.is_empty() && activate_chat_id.is_none() {
            return;
        }

        let mut affected_workspaces = HashSet::new();

        for record in open_records {
            let summary = ChatSummary::from(record);

            affected_workspaces.insert(summary.workspace_id.clone());
            self.external_sync_statuses.remove(&summary.chat_id);

            if let Some(existing) = self
                .chats
                .iter_mut()
                .find(|chat| chat.chat_id == summary.chat_id)
            {
                existing.title = summary.title;
                existing.auto_title = summary.auto_title;
                existing.has_custom_title = summary.has_custom_title;
                existing.provider_id = summary.provider_id;
                existing.provider_type = summary.provider_type;
                existing.hibernated = summary.hibernated;
                existing.has_external_update = false;
                existing.updated_at_ms = summary.updated_at_ms;
                existing.last_activity_at_ms = summary.last_activity_at_ms;
            } else {
                self.uncollapse_workspace(&summary.workspace_id);
                self.chats.insert(0, summary);
            }
        }

        for ws_id in affected_workspaces {
            self.sync_workspace_tab_order_for(&ws_id);
        }

        if let Some(target_id) = activate_chat_id
            && let Some(target) = self
                .chats
                .iter()
                .find(|chat| &chat.chat_id == target_id)
                .cloned()
        {
            self.uncollapse_workspace(&target.workspace_id);

            self.active_workspace_id = Some(target.workspace_id.clone());
            self.active_chat_id = Some(target.chat_id.clone());
            self.active_terminal_id = None;
            self.active_surface = ActiveSurface::Workspace;
            self.last_evicted_chat_id = self.background_views.touch(target.chat_id.clone());

            self.nav_history.push(self.current_nav_target());
        }

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: FieldPatch::from_option(self.active_workspace_id.clone()),
            active_chat_id: FieldPatch::from_option(self.active_chat_id.clone()),
            active_terminal_id: FieldPatch::from_option(self.active_terminal_id.clone()),
            collapsed_workspace_ids: Some(self.collapsed_workspaces.clone()),
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);
    }

    fn destroy_chat_drawers(&mut self, chat_id: &ChatId) {
        let drawer_ids: Vec<TerminalId> = self
            .terminals
            .iter()
            .filter(|term| term.drawer_chat_id() == Some(chat_id))
            .map(|term| term.id.clone())
            .collect();

        for drawer_id in drawer_ids {
            if let Some(registry) = self.runtime.terminal_registry() {
                registry.remove_and_shutdown(&drawer_id);
            }

            self.runtime.delete_terminal(&drawer_id);

            self.terminals.retain(|term| term.id != drawer_id);
        }
    }

    fn rebind_or_destroy_chat_drawers(&mut self, from_chat_id: &ChatId, to_chat_id: &ChatId) {
        let has_source_drawer = self
            .terminals
            .iter()
            .any(|term| term.drawer_chat_id() == Some(from_chat_id));

        if !has_source_drawer {
            return;
        }

        let target_has_drawer = self
            .terminals
            .iter()
            .any(|term| term.drawer_chat_id() == Some(to_chat_id));

        if target_has_drawer {
            self.destroy_chat_drawers(from_chat_id);

            return;
        }

        // Materialize the destination chat first when rebinding a persisted terminal drawer FK.
        self.ensure_chat_persisted(to_chat_id);
        self.runtime.rebind_chat_drawer(from_chat_id, to_chat_id);

        for term in &mut self.terminals {
            if let TerminalPlacement::ChatDrawer {
                chat_id: bound_id, ..
            } = &mut term.placement
                && bound_id == from_chat_id
            {
                *bound_id = to_chat_id.clone();
                term.updated_at_ms = now_ms();
            }
        }
    }

    pub(super) fn remove_open_chat_from_shell(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        let workspace_id = self
            .chats
            .iter()
            .find(|chat| &chat.chat_id == chat_id)
            .map(|chat| chat.workspace_id.clone());

        // Destroy any bound terminal drawer and inline HTML WebViews when a chat tab is closed,
        // archived, or deleted.
        self.destroy_chat_drawers(chat_id);

        nmd_chat_ui::release_chat_html_previews(chat_id, cx);

        self.chats.retain(|chat| &chat.chat_id != chat_id);
        self.drafts.remove(chat_id);
        self.pending_warm_chats.remove(chat_id);
        self.external_sync_statuses.remove(chat_id);
        self.background_views.remove(chat_id);
        self.nav_history.remove_chat(chat_id);

        if let Some(ws_id) = &workspace_id {
            self.sync_workspace_tab_order_for(ws_id);
        }

        if self.active_chat_id.as_ref() == Some(chat_id) {
            self.select_replacement_tab_after_close(workspace_id.as_ref());
        }
    }

    pub(super) fn prepend_workspace_tab_key(&mut self, workspace_id: &WorkspaceId, key: String) {
        let entry = self
            .workspace_tab_order
            .entry(workspace_id.clone())
            .or_default();

        entry.retain(|item| item != &key);
        entry.insert(0, key);
        self.sync_workspace_tab_order_for(workspace_id);
        self.align_workspace_chats_with_tab_order(workspace_id);
    }

    pub(super) fn replace_workspace_tab_key(
        &mut self,
        workspace_id: &WorkspaceId,
        old_key: &str,
        new_key: String,
    ) {
        if let Some(entries) = self.workspace_tab_order.get_mut(workspace_id)
            && let Some(slot) = entries.iter_mut().find(|item| item.as_str() == old_key)
        {
            *slot = new_key;
        }
    }

    pub(super) fn sync_workspace_tab_order_for(&mut self, workspace_id: &WorkspaceId) {
        let valid_chat_keys: Vec<String> = self
            .chats
            .iter()
            .filter(|chat| &chat.workspace_id == workspace_id)
            .map(|chat| chat_tab_order_key(&chat.chat_id))
            .collect();

        let valid_term_keys: Vec<String> = self
            .terminals
            .iter()
            .filter(|term| &term.workspace_id == workspace_id && term.is_workspace_tab())
            .map(|term| terminal_tab_order_key(&term.id))
            .collect();

        let valid_set: HashSet<&str> = valid_chat_keys
            .iter()
            .chain(valid_term_keys.iter())
            .map(String::as_str)
            .collect();

        let existing = self
            .workspace_tab_order
            .get(workspace_id)
            .cloned()
            .unwrap_or_default();

        let mut next_order: Vec<String> = Vec::with_capacity(valid_set.len());
        let mut seen: HashSet<String> = HashSet::new();

        for item in existing {
            let normalized = match WorkspaceTabRef::parse_order_key(&item) {
                WorkspaceTabRef::Chat(id) => chat_tab_order_key(&id),
                WorkspaceTabRef::Terminal(id) => terminal_tab_order_key(&id),
            };

            if valid_set.contains(normalized.as_str()) && seen.insert(normalized.clone()) {
                next_order.push(normalized);
            }
        }

        for key in valid_chat_keys.into_iter().chain(valid_term_keys) {
            if seen.insert(key.clone()) {
                next_order.push(key);
            }
        }

        let pinned_key_strings: Vec<String> = self
            .chats
            .iter()
            .filter(|chat| &chat.workspace_id == workspace_id && chat.pinned)
            .map(|chat| chat_tab_order_key(&chat.chat_id))
            .collect();

        let pinned_keys: HashSet<&str> = pinned_key_strings.iter().map(String::as_str).collect();

        if !pinned_keys.is_empty() {
            partition_pinned_first(&mut next_order, |key| pinned_keys.contains(key.as_str()));
        }

        if next_order.is_empty() {
            self.workspace_tab_order.remove(workspace_id);
        } else {
            self.workspace_tab_order
                .insert(workspace_id.clone(), next_order);
        }
    }

    fn is_tab_pinned(&self, tab: &WorkspaceTabRef) -> bool {
        match tab {
            WorkspaceTabRef::Chat(id) => self
                .chats
                .iter()
                .find(|chat| &chat.chat_id == id)
                .is_some_and(|chat| chat.pinned),
            WorkspaceTabRef::Terminal(_) => false,
        }
    }

    fn align_workspace_chats_with_tab_order(&mut self, workspace_id: &WorkspaceId) {
        let Some(entries) = self.workspace_tab_order.get(workspace_id) else {
            return;
        };

        let ordered_chats: Vec<ChatId> = entries
            .iter()
            .filter_map(|raw| match WorkspaceTabRef::parse_order_key(raw) {
                WorkspaceTabRef::Chat(id) => Some(id),
                WorkspaceTabRef::Terminal(_) => None,
            })
            .collect();

        let slot_indices: Vec<usize> = self
            .chats
            .iter()
            .enumerate()
            .filter_map(|(idx, chat)| (&chat.workspace_id == workspace_id).then_some(idx))
            .collect();

        if slot_indices.len() != ordered_chats.len() {
            return;
        }

        let mut reordered: Vec<ChatSummary> = Vec::with_capacity(slot_indices.len());

        for id in &ordered_chats {
            if let Some(chat) = self.chats.iter().find(|c| &c.chat_id == id) {
                reordered.push(chat.clone());
            }
        }

        if reordered.len() == slot_indices.len() {
            for (slot_idx, chat) in slot_indices.into_iter().zip(reordered) {
                self.chats[slot_idx] = chat;
            }
        }
    }

    pub(super) fn select_replacement_tab_after_close(
        &mut self,
        preferred_workspace: Option<&WorkspaceId>,
    ) {
        let replacement = preferred_workspace
            .and_then(|ws_id| {
                self.workspace_tabs(ws_id)
                    .into_iter()
                    .next()
                    .map(|t| (ws_id.clone(), t))
            })
            .or_else(|| {
                self.workspaces.iter().find_map(|ws| {
                    self.workspace_tabs(&ws.id)
                        .into_iter()
                        .next()
                        .map(|t| (ws.id.clone(), t))
                })
            });

        match replacement {
            Some((ws_id, WorkspaceTabRef::Chat(chat_id))) => {
                self.active_workspace_id = Some(ws_id);
                self.active_chat_id = Some(chat_id.clone());
                self.active_terminal_id = None;
                self.last_evicted_chat_id = self.background_views.touch(chat_id);

                self.clear_foreground_chat_unread();
            }
            Some((ws_id, WorkspaceTabRef::Terminal(term_id))) => {
                self.active_workspace_id = Some(ws_id);
                self.active_chat_id = None;
                self.active_terminal_id = Some(term_id);
            }
            None => {
                self.active_chat_id = None;
                self.active_terminal_id = None;
            }
        }
    }

    /// Reorders any mixed Chat or Terminal tab within `workspace_id`.
    pub fn reorder_workspace_tab(
        &mut self,
        workspace_id: &WorkspaceId,
        source: &WorkspaceTabRef,
        target: &WorkspaceTabRef,
        cx: &mut Context<Self>,
    ) {
        if source == target || self.is_tab_pinned(source) != self.is_tab_pinned(target) {
            return;
        }

        self.sync_workspace_tab_order_for(workspace_id);

        let src_key = source.order_key();
        let dst_key = target.order_key();

        let Some(entries) = self.workspace_tab_order.get_mut(workspace_id) else {
            return;
        };

        let Some(src_idx) = entries.iter().position(|entry| entry == &src_key) else {
            return;
        };

        let Some(dst_idx) = entries.iter().position(|entry| entry == &dst_key) else {
            return;
        };

        let moved = entries.remove(src_idx);

        entries.insert(dst_idx, moved);

        self.align_workspace_chats_with_tab_order(workspace_id);

        self.persist_desktop_ui(DesktopUiStatePatch {
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_changed(StateChange::LAYOUT, cx);
    }

    pub fn update_chat_phase(
        &mut self,
        chat_id: &ChatId,
        phase: ChatPhase,
        cx: &mut Context<Self>,
    ) {
        self.update_chat_phase_with_approval_subagent(chat_id, phase, None, cx);
    }

    pub fn update_chat_phase_with_approval_subagent(
        &mut self,
        chat_id: &ChatId,
        phase: ChatPhase,
        approval_subagent_label: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        if self.apply_chat_phase_mut(chat_id, phase, approval_subagent_label, cx) {
            self.notify_changed(StateChange::FEED, cx);
        }
    }

    fn apply_chat_phase_mut(
        &mut self,
        chat_id: &ChatId,
        phase: ChatPhase,
        approval_subagent_label: Option<&str>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(chat) = self.chats.iter_mut().find(|chat| &chat.chat_id == chat_id) else {
            return false;
        };

        if chat.phase == phase {
            return false;
        }

        let prev_phase = chat.phase;
        let raw_title = chat.title.clone();
        let latest_preview = chat.activity.latest_preview.clone();
        let pending_blocker_title = chat.activity.pending_blocker_title.clone();

        chat.phase = phase;

        let is_foreground_chat = self.window_visible
            && self.window_active
            && self.active_surface == ActiveSurface::Workspace
            && self.active_terminal_id.is_none()
            && self.active_chat_id.as_ref() == Some(chat_id);

        if !is_foreground_chat
            && (phase == ChatPhase::Error
                || (matches!(
                    prev_phase,
                    ChatPhase::Prompting | ChatPhase::AwaitingPermission
                ) && phase == ChatPhase::Ready))
        {
            chat.activity.has_unread = true;
        }

        if let Some(ty) = evaluate_phase_notification(PhaseNotificationInput {
            prev_phase,
            next_phase: phase,
            is_foreground_chat,
            notify_on_turn_complete: self.preferences.notify_on_turn_complete,
            notify_on_approval: self.preferences.notify_on_approval,
        }) {
            let chat_title = display_chat_title(&raw_title, cx);
            let show_output = self.preferences.notify_show_output_preview;

            let (title, body) = match ty {
                DesktopNotificationType::TurnComplete => {
                    let preview = show_output
                        .then_some(latest_preview.as_deref())
                        .flatten()
                        .map(str::trim)
                        .filter(|text| !text.is_empty());

                    if let Some(preview) = preview {
                        (
                            format!(
                                "{chat_title} · {}",
                                tr!(cx, "settings.notify_turn_complete_title")
                            ),
                            preview.to_string(),
                        )
                    } else {
                        (
                            tr!(cx, "settings.notify_turn_complete_title").to_string(),
                            tr!(cx, "settings.notify_turn_complete_body", chat = chat_title)
                                .to_string(),
                        )
                    }
                }
                DesktopNotificationType::ApprovalNeeded => {
                    let detail = show_output
                        .then_some(pending_blocker_title.as_deref())
                        .flatten()
                        .map(str::trim)
                        .filter(|text| !text.is_empty());

                    let (title, base_body) = if let Some(detail) = detail {
                        (
                            format!(
                                "{chat_title} · {}",
                                tr!(cx, "settings.notify_approval_title")
                            ),
                            detail.to_string(),
                        )
                    } else {
                        (
                            tr!(cx, "settings.notify_approval_title").to_string(),
                            tr!(cx, "settings.notify_approval_body", chat = chat_title).to_string(),
                        )
                    };

                    let body = approval_subagent_label
                        .map(str::trim)
                        .filter(|label| !label.is_empty())
                        .map_or(base_body.clone(), |label| format!("[{label}] {base_body}"));

                    (title, body)
                }
            };

            self.dispatch_desktop_notification(
                DesktopNotification {
                    ty,
                    chat_id: Some(chat_id.clone()),
                    title,
                    body,
                },
                cx,
            );
        }

        true
    }

    fn apply_chat_activity_mut(
        &mut self,
        chat_id: &ChatId,
        mut activity: ChatActivitySummary,
    ) -> bool {
        let Some(chat) = self.chats.iter_mut().find(|c| &c.chat_id == chat_id) else {
            return false;
        };

        // Preserve unread flag until cleared via `mark_chat_read` or `select_chat`.
        activity.has_unread = chat.activity.has_unread || activity.has_unread;

        if chat.activity == activity {
            return false;
        }

        chat.activity = activity;

        true
    }

    /// Updates a chat's aggregated live activity (subagents, background tasks, plan progress,
    /// pending blockers, latest preview) while preserving unread state.
    pub fn sync_chat_activity(
        &mut self,
        chat_id: &ChatId,
        activity: ChatActivitySummary,
        cx: &mut Context<Self>,
    ) {
        if self.apply_chat_activity_mut(chat_id, activity) {
            self.notify_changed(StateChange::FEED, cx);
        }
    }

    /// Clears the unread indicator on `chat_id`.
    pub fn mark_chat_read(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        #[cfg(not(test))]
        dismiss_os_notification(chat_id);

        let Some(chat) = self.chats.iter_mut().find(|c| &c.chat_id == chat_id) else {
            return;
        };

        if !chat.activity.has_unread {
            return;
        }

        chat.activity.has_unread = false;

        self.notify_changed(StateChange::FEED, cx);
    }

    /// Consumes a queued background harness warm-up marker for a resumed chat.
    pub fn take_pending_warm_chat(&mut self, chat_id: &ChatId) -> bool {
        self.pending_warm_chats.remove(chat_id)
    }

    pub(super) fn dispatch_desktop_notification(
        &self,
        notification: DesktopNotification,
        cx: &mut Context<Self>,
    ) {
        #[cfg(test)]
        if let Some(sink) = self.notification_sink.as_ref() {
            sink(notification);

            return;
        }

        #[cfg(not(test))]
        {
            submit_os_notification(notification, cx);
        }

        #[cfg(test)]
        let _ = (notification, cx);
    }

    fn apply_chat_title_mut(&mut self, chat_id: &ChatId, title: &str) -> bool {
        let trimmed = title.trim();

        let Some(chat) = self.chats.iter_mut().find(|chat| &chat.chat_id == chat_id) else {
            return false;
        };

        if chat.title == trimmed {
            return false;
        }

        chat.title = trimmed.to_string();

        if !chat.has_custom_title {
            chat.auto_title.clone_from(&chat.title);
        }

        true
    }

    pub fn sync_chat_title(&mut self, chat_id: &ChatId, title: String, cx: &mut Context<Self>) {
        if self.apply_chat_title_mut(chat_id, &title) {
            self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);
        }
    }

    fn apply_chat_updated_at_mut(&mut self, chat_id: &ChatId, updated_at_ms: u64) -> bool {
        if updated_at_ms == 0 {
            return false;
        }

        let Some(chat) = self.chats.iter_mut().find(|chat| &chat.chat_id == chat_id) else {
            return false;
        };

        let mut changed = false;

        if chat
            .last_activity_at_ms
            .is_none_or(|prev| updated_at_ms > prev)
        {
            chat.last_activity_at_ms = Some(updated_at_ms);
            changed = true;
        }

        if updated_at_ms > chat.updated_at_ms {
            chat.updated_at_ms = updated_at_ms;
            changed = true;
        }

        changed
    }

    fn apply_clear_chat_last_activity_mut(&mut self, chat_id: &ChatId) -> bool {
        let Some(chat) = self.chats.iter_mut().find(|chat| &chat.chat_id == chat_id) else {
            return false;
        };

        if chat.last_activity_at_ms.is_none() {
            return false;
        }

        chat.last_activity_at_ms = None;

        true
    }

    /// Clears a chat's last-activity timestamp when its transcript becomes empty again
    /// (for example after rewinding to the start or rolling back a failed first prompt).
    pub fn clear_chat_last_activity(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        if self.apply_clear_chat_last_activity_mut(chat_id) {
            self.notify_changed(StateChange::FEED, cx);
        }
    }

    /// Advances a chat's last-activity timestamp monotonically when newer user prompts or agent
    /// replies arrive so sidebar tabs, feed cards, and quick search reflect live recency.
    pub fn sync_chat_updated_at(
        &mut self,
        chat_id: &ChatId,
        updated_at_ms: u64,
        cx: &mut Context<Self>,
    ) {
        if self.apply_chat_updated_at_mut(chat_id, updated_at_ms) {
            self.notify_changed(StateChange::FEED, cx);
        }
    }

    /// Coalesces activity, timestamp, phase, external-sync reset, and title updates from a single
    /// `ChatViewEvent::SlotsChanged` into one `AppState` notification.
    pub fn sync_chat_slots_batch(
        &mut self,
        chat_id: &ChatId,
        activity: ChatActivitySummary,
        last_activity_patch: FieldPatch<u64>,
        phase_update: Option<(ChatPhase, Option<&str>)>,
        title_update: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let mut changed = self.apply_chat_activity_mut(chat_id, activity);

        match last_activity_patch {
            FieldPatch::Set(ts) => {
                changed |= self.apply_chat_updated_at_mut(chat_id, ts);
            }
            FieldPatch::Clear => {
                changed |= self.apply_clear_chat_last_activity_mut(chat_id);
            }
            FieldPatch::Unchanged => {}
        }

        if let Some((phase, approval_label)) = phase_update {
            changed |= self.apply_chat_phase_mut(chat_id, phase, approval_label, cx);

            if phase.is_working() {
                changed |= self.apply_clear_external_sync_modified_mut(chat_id);
            }
        }

        let title_changed =
            title_update.is_some_and(|title| self.apply_chat_title_mut(chat_id, title));

        if changed || title_changed {
            let mask = if title_changed {
                StateChange::FEED.union(StateChange::CHATS_CATALOG)
            } else {
                StateChange::FEED
            };

            self.notify_changed(mask, cx);
        }
    }

    pub fn switch_chat_provider(
        &mut self,
        chat_id: &ChatId,
        provider_id: &ProviderId,
        cx: &mut Context<Self>,
    ) -> Result<bool> {
        let Some(pos) = self.chats.iter().position(|chat| &chat.chat_id == chat_id) else {
            bail!("conversation not found");
        };

        if &self.chats[pos].provider_id == provider_id {
            return Ok(false);
        }

        let Some(provider) = self.provider_by_id(provider_id) else {
            bail!("provider not found");
        };

        let provider_kind = provider.ty();

        if self.chats[pos].persisted {
            self.runtime.update_chat_provider(chat_id, provider);
        } else {
            self.runtime
                .update_unpersisted_chat_provider(chat_id, provider);
        }

        let chat = &mut self.chats[pos];

        chat.provider_id = provider_id.clone();
        chat.provider_type = provider_kind;
        chat.last_mode_id = None;
        chat.last_model_id = None;
        chat.last_thought_level = None;
        chat.updated_at_ms = now_ms();

        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);

        Ok(true)
    }
}
