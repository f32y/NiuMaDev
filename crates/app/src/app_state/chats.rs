//! Workspace chat selection, lifecycle mutations, external sync updates, and state notifications.

use std::collections::HashSet;

use anyhow::{Context as _, Result, bail};
use gpui::{App, Context, Task};
use nmd_app_core::{
    EmptyChatDisposition, EmptyChatDispositionInput, resolve_empty_chat_disposition,
};
use nmd_base::FieldPatch;
use nmd_base::id::{ChatId, ProviderId, TerminalId, WorkspaceId};
use nmd_chat::agent_client::normalize_chat_title;
use nmd_chat_ui::release_chat_html_previews;
use nmd_i18n::tr;
use nmd_protocol::chat::{ChatPhase, StoredComposerDraft};
use nmd_protocol::workspace::{
    ChatLifecycle, ExternalChatSyncState, ExternalChatSyncStatus, WorkspaceType,
};
use nmd_storage::records::{ChatRecord, TerminalPlacement};

use super::models::{
    ActiveSurface, ChatActivitySummary, ChatSummary, DesktopUiStatePatch, FallbackActiveTarget,
    WorkspaceTabRef, apply_workspace_tab_order, chat_tab_order_key, display_chat_title,
    resolve_fallback_active_target,
};
use super::{AppState, StateChange};
use crate::app_runtime::now_ms;
use crate::notifications::{
    DesktopNotification, DesktopNotificationType, PhaseNotificationInput,
    evaluate_phase_notification,
};
#[cfg(not(test))]
use crate::notifications::{dismiss_os_notification, submit_os_notification};

#[derive(Clone, Copy)]
pub(super) enum PersistLayout {
    Selection,
    WithTabOrder,
    WithSidebar,
}

pub(super) enum ActiveTarget {
    Workspace(WorkspaceId),
    Chat(WorkspaceId, ChatId),
    Terminal(WorkspaceId, TerminalId),
}

impl From<FallbackActiveTarget> for ActiveTarget {
    fn from(target: FallbackActiveTarget) -> Self {
        match target {
            FallbackActiveTarget::Workspace(ws_id) => Self::Workspace(ws_id),
            FallbackActiveTarget::Chat(ws_id, chat_id) => Self::Chat(ws_id, chat_id),
            FallbackActiveTarget::Terminal(ws_id, term_id) => Self::Terminal(ws_id, term_id),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum UnreadClear {
    None,
    IfForeground,
    Always,
}

pub(super) enum ChatTeardown<'a> {
    Close,
    Delete,
    DeleteKeepDrawers,
    ReplaceWith(&'a ChatId),
}

fn format_phase_notification(
    ty: DesktopNotificationType,
    raw_title: &str,
    detail: Option<&str>,
    approval_subagent_label: Option<&str>,
    cx: &Context<AppState>,
) -> (String, String) {
    let chat_title = display_chat_title(raw_title, cx);
    let detail = detail.map(str::trim).filter(|t| !t.is_empty());

    let (heading, fallback_body) = match ty {
        DesktopNotificationType::TurnComplete => (
            tr!(cx, "settings.notify_turn_complete_title"),
            tr!(cx, "settings.notify_turn_complete_body", chat = chat_title),
        ),
        DesktopNotificationType::ApprovalNeeded => (
            tr!(cx, "settings.notify_approval_title"),
            tr!(cx, "settings.notify_approval_body", chat = chat_title),
        ),
    };

    let (title, base_body) = match detail {
        Some(text) => (format!("{chat_title} · {heading}"), text.to_string()),
        None => (heading.to_string(), fallback_body.to_string()),
    };

    let body = if ty == DesktopNotificationType::ApprovalNeeded {
        approval_subagent_label
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map_or(base_body.clone(), |l| format!("[{l}] {base_body}"))
    } else {
        base_body
    };

    (title, body)
}

impl AppState {
    pub(super) fn chat_ref(&self, chat_id: &ChatId) -> Option<&ChatSummary> {
        self.chats.iter().find(|c| &c.chat_id == chat_id)
    }

    pub(super) fn chat_mut(&mut self, chat_id: &ChatId) -> Option<&mut ChatSummary> {
        self.chats.iter_mut().find(|c| &c.chat_id == chat_id)
    }

    pub(super) fn persist_active_selection(&self, layout: PersistLayout) {
        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: FieldPatch::from_option(self.sel.workspace_id.clone()),
            active_chat_id: FieldPatch::from_option(self.sel.chat_id.clone()),
            active_terminal_id: FieldPatch::from_option(self.sel.terminal_id.clone()),
            collapsed_workspace_ids: matches!(layout, PersistLayout::WithSidebar)
                .then(|| self.layout.collapsed_ws.clone()),
            workspace_tab_order: matches!(
                layout,
                PersistLayout::WithTabOrder | PersistLayout::WithSidebar
            )
            .then(|| self.layout.tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });
    }

    /// Transactionally switches active surface/workspace/chat/terminal, updates background LRU,
    /// clears unread status as requested, records navigation history, and persists layout.
    pub(super) fn activate_selection(
        &mut self,
        target: ActiveTarget,
        push_nav: bool,
        unread_clear: UnreadClear,
        persist: Option<PersistLayout>,
        cx: &App,
    ) {
        self.activate_selection_inner(target, push_nav, unread_clear, persist, Some(cx));
    }

    pub(super) fn activate_selection_inner(
        &mut self,
        target: ActiveTarget,
        push_nav: bool,
        unread_clear: UnreadClear,
        persist: Option<PersistLayout>,
        cx: Option<&App>,
    ) {
        self.sel.surface = ActiveSurface::Workspace;

        match target {
            ActiveTarget::Workspace(ws_id) => {
                self.sel.workspace_id = Some(ws_id);
                self.sel.chat_id = None;
                self.sel.terminal_id = None;
            }
            ActiveTarget::Chat(ws_id, chat_id) => {
                self.sel.workspace_id = Some(ws_id);
                self.sel.chat_id = Some(chat_id.clone());
                self.sel.terminal_id = None;

                if self.chat_ref(&chat_id).is_some_and(|c| !c.hibernated) {
                    self.sel.last_evicted_chat = self.sel.bg_views.touch(chat_id.clone());
                }

                match unread_clear {
                    UnreadClear::Always => {
                        if let Some(chat) = self.chat_mut(&chat_id) {
                            chat.activity.has_unread = false;
                        }

                        #[cfg(not(test))]
                        if let Some(cx) = cx {
                            dismiss_os_notification(&chat_id, cx);
                        }

                        #[cfg(test)]
                        let _ = cx;
                    }
                    UnreadClear::IfForeground => {
                        if let Some(cx) = cx {
                            self.clear_foreground_chat_unread(cx);
                        }
                    }
                    UnreadClear::None => {}
                }
            }
            ActiveTarget::Terminal(ws_id, term_id) => {
                self.sel.workspace_id = Some(ws_id);
                self.sel.chat_id = None;
                self.sel.terminal_id = Some(term_id);
            }
        }

        if push_nav {
            self.sel.nav.push(self.current_nav_target());
        }

        if let Some(layout) = persist {
            self.persist_active_selection(layout);
        }
    }

    /// Cleans up per-chat shell state (bound drawers, HTML previews, right panel, drafts,
    /// warm-up markers, pending jumps, external sync status, background LRU, and nav history).
    pub(super) fn teardown_chat_shell_state(
        &mut self,
        chat_id: &ChatId,
        mode: ChatTeardown<'_>,
        cx: &mut Context<Self>,
    ) {
        match mode {
            ChatTeardown::Close => {
                self.destroy_chat_drawers(chat_id);
                self.cleanup_right_panel_for_chat(chat_id, false);
                self.sel.nav.remove_chat(chat_id);
            }
            ChatTeardown::Delete => {
                self.destroy_chat_drawers(chat_id);
                self.cleanup_right_panel_for_chat(chat_id, true);
                self.sel.nav.remove_chat(chat_id);
            }
            ChatTeardown::DeleteKeepDrawers => {
                self.cleanup_right_panel_for_chat(chat_id, true);
                self.sel.nav.remove_chat(chat_id);
            }
            ChatTeardown::ReplaceWith(target_id) => {
                self.rebind_or_destroy_chat_drawers(chat_id, target_id);
                self.rp.panels.remove(chat_id);
                self.sel.nav.replace_chat(chat_id, target_id);
            }
        }

        release_chat_html_previews(chat_id, cx);
        self.drafts.remove(chat_id);
        self.pending.warm_chats.remove(chat_id);

        if self
            .pending
            .jump
            .as_ref()
            .is_some_and(|j| &j.chat_id == chat_id)
        {
            self.pending.jump = None;
        }

        self.external_sync_statuses.remove(chat_id);
        self.sel.bg_views.remove(chat_id);
    }

    pub(super) fn apply_workspace_selection(
        &mut self,
        workspace_id: &WorkspaceId,
        cx: &App,
    ) -> bool {
        if !self.workspaces.iter().any(|ws| &ws.id == workspace_id) {
            return false;
        }

        let (target_chat_id, target_term_id) =
            match self.workspace_tabs(workspace_id).into_iter().next() {
                Some(WorkspaceTabRef::Chat(id)) => (Some(id), None),
                Some(WorkspaceTabRef::Terminal(id)) => (None, Some(id)),
                None => (None, None),
            };

        if self.sel.surface == ActiveSurface::Workspace
            && self.sel.workspace_id.as_ref() == Some(workspace_id)
            && self.sel.chat_id == target_chat_id
            && self.sel.terminal_id == target_term_id
        {
            return target_chat_id.is_some() && self.clear_foreground_chat_unread(cx);
        }

        let target = match (target_chat_id, target_term_id) {
            (Some(id), _) => ActiveTarget::Chat(workspace_id.clone(), id),
            (None, Some(id)) => ActiveTarget::Terminal(workspace_id.clone(), id),
            (None, None) => ActiveTarget::Workspace(workspace_id.clone()),
        };

        self.activate_selection(
            target,
            true,
            UnreadClear::IfForeground,
            Some(PersistLayout::Selection),
            cx,
        );

        true
    }

    pub fn select_workspace(&mut self, workspace_id: &WorkspaceId, cx: &mut Context<Self>) {
        let changed = self.apply_workspace_selection(workspace_id, cx);
        self.notify_if(changed, StateChange::FEED, cx);
    }

    pub fn select_chat(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        let Some(ws_id) = self.chat_ref(chat_id).map(|c| c.workspace_id.clone()) else {
            return;
        };

        if self.sel.surface == ActiveSurface::Workspace
            && self.sel.chat_id.as_ref() == Some(chat_id)
            && self.sel.terminal_id.is_none()
        {
            self.mark_chat_read(chat_id, cx);
            self.notify_if(self.pending.jump.is_some(), StateChange::LAYOUT, cx);
            return;
        }

        self.activate_selection(
            ActiveTarget::Chat(ws_id, chat_id.clone()),
            true,
            UnreadClear::Always,
            Some(PersistLayout::Selection),
            cx,
        );

        self.notify_changed(StateChange::FEED, cx);
    }

    fn insert_and_activate_chat(
        &mut self,
        summary: ChatSummary,
        cx: &mut Context<Self>,
    ) -> ChatSummary {
        self.chats.insert(0, summary.clone());
        self.uncollapse_workspace(&summary.workspace_id);
        self.prepend_workspace_tab_key(&summary.workspace_id, chat_tab_order_key(&summary.chat_id));

        self.activate_selection(
            ActiveTarget::Chat(summary.workspace_id.clone(), summary.chat_id.clone()),
            true,
            UnreadClear::None,
            Some(PersistLayout::WithSidebar),
            cx,
        );

        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);

        summary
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

        Ok(self.insert_and_activate_chat(summary, cx))
    }

    fn is_chat_persisted(&self, chat_id: &ChatId) -> bool {
        self.chat_ref(chat_id).is_none_or(|c| c.persisted)
    }

    /// Materializes a lazily created local chat record into SQLite before any persistence-requiring
    /// action (prompt submission, fork, side chat, bound terminal drawer, or archive).
    pub fn ensure_chat_persisted(&mut self, chat_id: &ChatId) -> bool {
        let Some(chat) = self.chat_mut(chat_id) else {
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
        self.chat_ref(chat_id).is_some()
    }

    fn has_draft_owner(&self, chat_id: &ChatId) -> bool {
        self.has_open_chat(chat_id)
            || self
                .rp
                .panels
                .values()
                .any(|p| p.side_chat(chat_id).is_some())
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

        if draft.is_empty() {
            self.clear_chat_draft(chat_id);
            return;
        }

        let whitespace_only = draft.text.trim().is_empty()
            && draft.attachments.is_empty()
            && draft.references.is_empty();

        if (!self.is_chat_persisted(chat_id) && whitespace_only)
            || self.drafts.get(chat_id) == Some(&draft)
        {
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
        if self.drafts.remove(chat_id).is_some() || self.is_chat_persisted(chat_id) {
            self.runtime.delete_draft(chat_id);
        }
    }

    pub fn rename_chat(
        &mut self,
        chat_id: &ChatId,
        raw_title: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let Some(pos) = self.chats.iter().position(|c| &c.chat_id == chat_id) else {
            bail!("conversation not found");
        };

        let chat = &self.chats[pos];
        let custom = raw_title
            .map(normalize_chat_title)
            .filter(|t| !t.is_empty());

        if chat.has_custom_title.then_some(chat.title.as_str()) == custom.as_deref() {
            return Ok(());
        }

        let (live_title, updated_at_ms) = if chat.persisted {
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
            let restored = live_title
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| slot.auto_title.clone());
            slot.auto_title = restored.clone();
            slot.title = restored;
        }

        slot.updated_at_ms = updated_at_ms;
        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);

        Ok(())
    }

    #[cfg(test)]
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
        self.insert_and_activate_chat(ChatSummary::from(forked), cx)
    }

    fn hibernate_chat_inner(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) -> bool {
        self.pending.warm_chats.remove(chat_id);
        release_chat_html_previews(chat_id, cx);

        if self.is_chat_persisted(chat_id) {
            self.runtime.hibernate_chat(chat_id, cx);
        } else {
            self.runtime.discard_unpersisted_chat(chat_id, cx);
        }

        self.sel.bg_views.remove(chat_id);

        if let Some(chat) = self.chat_mut(chat_id)
            && (!chat.hibernated || chat.phase != ChatPhase::Idle)
        {
            chat.hibernated = true;
            chat.phase = ChatPhase::Idle;
            return true;
        }

        false
    }

    pub fn hibernate_chat(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        // Hibernating a chat also hibernates its bound terminal drawer while preserving `open`.
        let changed =
            self.hibernate_chat_inner(chat_id, cx) | self.hibernate_chat_drawer_inner(chat_id);

        self.notify_if(
            changed,
            StateChange::CHATS_CATALOG.union(StateChange::FEED),
            cx,
        );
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
        let Some((ws_id, persisted, unpersisted)) = self.chat_mut(chat_id).map(|c| {
            c.hibernated = false;
            (
                c.workspace_id.clone(),
                c.persisted,
                (!c.persisted).then(|| (c.provider_id.clone(), c.to_local_chat_record())),
            )
        }) else {
            return;
        };

        if let Some((provider_id, record)) = unpersisted {
            if let Some(provider) = self
                .provider_by_id(&provider_id)
                .or_else(|| self.default_provider())
                .cloned()
            {
                self.runtime.register_dormant_local_chat(record, &provider);
            }
        } else if persisted {
            self.runtime.mark_chat_resumed(chat_id);
            self.pending.warm_chats.insert(chat_id.clone());
            self.resume_chat_drawer_inner(chat_id);
            let bridge = self.runtime.clone();
            let target_id = chat_id.clone();

            cx.spawn(async move |this, cx| {
                let Some((mode, model, thought)) = bridge.chat_saved_options(&target_id).await
                else {
                    return;
                };

                let _ = this.update(cx, |this, cx| {
                    if let Some(chat) = this.chat_mut(&target_id)
                        && (chat.last_mode_id != mode
                            || chat.last_model_id != model
                            || chat.last_thought_level != thought)
                    {
                        chat.last_mode_id = mode;
                        chat.last_model_id = model;
                        chat.last_thought_level = thought;
                        this.notify_changed(
                            StateChange::CHATS_CATALOG.union(StateChange::FEED),
                            cx,
                        );
                    }
                });
            })
            .detach();
        }

        let layout = if persist_tab_order {
            PersistLayout::WithTabOrder
        } else {
            PersistLayout::Selection
        };

        self.activate_selection(
            ActiveTarget::Chat(ws_id, chat_id.clone()),
            false,
            UnreadClear::Always,
            Some(layout),
            cx,
        );

        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);
    }

    /// Resets a conversation in place inside the sidebar tab list, preserving tab order,
    /// provider, and any bound bottom terminal drawer (zero PTY restart).
    pub fn reset_chat(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) -> Result<ChatSummary> {
        let old = self
            .chat_ref(chat_id)
            .cloned()
            .context("conversation not found")?;

        let provider = self
            .provider_by_id(&old.provider_id)
            .or_else(|| self.default_provider())
            .cloned()
            .context("no provider configured")?;

        let record = self.runtime.reset_local_chat(
            chat_id,
            old.workspace_id,
            old.cwd,
            old.last_mode_id,
            old.last_model_id,
            old.last_thought_level,
            (!old.persisted).then_some(old.created_at_ms as i64),
            &provider,
            cx,
        );
        let mut summary = ChatSummary::from(record);
        summary.persisted = false;

        if let Some(pos) = self.chats.iter().position(|c| &c.chat_id == chat_id) {
            self.chats[pos] = summary.clone();
        } else {
            self.chats.insert(0, summary.clone());
        }

        self.teardown_chat_shell_state(chat_id, ChatTeardown::ReplaceWith(&summary.chat_id), cx);

        self.replace_workspace_tab_key(
            &summary.workspace_id,
            &chat_tab_order_key(chat_id),
            chat_tab_order_key(&summary.chat_id),
        );

        self.sync_workspace_tab_order_for(&summary.workspace_id);

        if self.sel.chat_id.as_ref() == Some(chat_id)
            || (self.sel.chat_id.is_none() && self.sel.terminal_id.is_none())
        {
            self.activate_selection(
                ActiveTarget::Chat(summary.workspace_id.clone(), summary.chat_id.clone()),
                false,
                UnreadClear::None,
                None,
                cx,
            );
        }

        self.persist_active_selection(PersistLayout::WithTabOrder);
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
            .filter(|c| &c.workspace_id == workspace_id && !c.hibernated)
            .map(|c| c.chat_id.clone())
            .collect();

        let target_terms: Vec<(TerminalId, bool)> = self
            .terminals
            .iter()
            .filter(|t| &t.workspace_id == workspace_id && !t.hibernated)
            .map(|t| (t.id.clone(), t.is_workspace_tab()))
            .collect();

        if target_ids.is_empty() && target_terms.is_empty() {
            return 0;
        }

        for chat_id in &target_ids {
            self.hibernate_chat_inner(chat_id, cx);
        }

        let mut hibernated = target_ids.len();

        for (term_id, is_tab) in &target_terms {
            self.hibernate_terminal_inner(term_id);

            if *is_tab {
                hibernated += 1;
            }
        }

        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);

        hibernated
    }

    fn close_or_delete_in_runtime(&self, chat_id: &ChatId, delete: bool, cx: &mut Context<Self>) {
        if !self.is_chat_persisted(chat_id) {
            self.runtime.discard_unpersisted_chat(chat_id, cx);
        } else if delete {
            self.runtime.delete_chat_record(chat_id, cx);
        } else {
            self.runtime.close_chat_tab(chat_id, cx);
        }
    }

    fn finish_chat_removal(
        &mut self,
        chat_id: &ChatId,
        mode: ChatTeardown<'_>,
        cx: &mut Context<Self>,
    ) {
        self.remove_open_chat_from_shell(chat_id, mode, cx);
        self.persist_active_selection(PersistLayout::WithTabOrder);
        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);
    }

    pub fn close_chat_tab(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) -> Result<()> {
        self.close_or_delete_in_runtime(chat_id, false, cx);
        self.finish_chat_removal(chat_id, ChatTeardown::Close, cx);

        Ok(())
    }

    #[cfg(test)]
    pub fn close_workspace_tabs(
        &mut self,
        workspace_id: &WorkspaceId,
        cx: &mut Context<Self>,
    ) -> Result<usize> {
        self.close_workspace_tabs_with_keep(workspace_id, None, cx)
    }

    pub fn close_workspace_tabs_with_keep(
        &mut self,
        workspace_id: &WorkspaceId,
        keep: Option<&WorkspaceTabRef>,
        cx: &mut Context<Self>,
    ) -> Result<usize> {
        let target_ids: Vec<ChatId> = self
            .chats
            .iter()
            .filter(|c| {
                &c.workspace_id == workspace_id
                    && !c.pinned
                    && !matches!(keep, Some(WorkspaceTabRef::Chat(id)) if id == &c.chat_id)
            })
            .map(|c| c.chat_id.clone())
            .collect();

        let target_term_ids: Vec<TerminalId> = self
            .terminals
            .iter()
            .filter(|t| {
                &t.workspace_id == workspace_id
                    && t.is_workspace_tab()
                    && !matches!(keep, Some(WorkspaceTabRef::Terminal(id)) if id == &t.id)
            })
            .map(|t| t.id.clone())
            .collect();

        if target_ids.is_empty() && target_term_ids.is_empty() {
            return Ok(0);
        }

        for chat_id in &target_ids {
            self.close_or_delete_in_runtime(chat_id, false, cx);
            self.remove_open_chat_from_shell(chat_id, ChatTeardown::Close, cx);
        }

        for term_id in &target_term_ids {
            self.remove_terminal_from_shell(term_id, cx)?;
        }

        self.persist_active_selection(PersistLayout::WithTabOrder);
        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);

        Ok(target_ids.len() + target_term_ids.len())
    }

    fn persist_tab_order_and_notify_layout(&mut self, cx: &mut Context<Self>) {
        self.persist_desktop_ui(DesktopUiStatePatch {
            workspace_tab_order: Some(self.layout.tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });
        self.notify_changed(StateChange::LAYOUT, cx);
    }

    pub fn set_chat_pinned(
        &mut self,
        chat_id: &ChatId,
        pinned: bool,
        cx: &mut Context<Self>,
    ) -> Result<bool> {
        let Some(idx) = self.chats.iter().position(|c| &c.chat_id == chat_id) else {
            return Ok(false);
        };

        if self.chats[idx].pinned == pinned {
            return Ok(false);
        }

        let now = now_ms();
        let ws_id = self.chats[idx].workspace_id.clone();
        let persisted = self.chats[idx].persisted;
        self.chats[idx].pinned = pinned;
        self.chats[idx].updated_at_ms = now;
        self.sync_workspace_tab_order_for(&ws_id);

        let key = chat_tab_order_key(chat_id);

        let pinned_others = self
            .chats
            .iter()
            .filter(|c| c.workspace_id == ws_id && &c.chat_id != chat_id && c.pinned)
            .count();

        if let Some(entries) = self.layout.tab_order.get_mut(&ws_id) {
            entries.retain(|item| item != &key);
            entries.insert(pinned_others.min(entries.len()), key);
        }

        self.sync_workspace_tab_order_for(&ws_id);

        if persisted {
            self.runtime.set_chat_pinned(chat_id, pinned, now);
        }

        self.persist_tab_order_and_notify_layout(cx);

        Ok(true)
    }

    pub fn archive_chat(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) -> Result<()> {
        self.ensure_chat_persisted(chat_id);
        self.runtime.archive_chat(chat_id, cx);
        self.finish_chat_removal(chat_id, ChatTeardown::Close, cx);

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
        if let Some(existing) = self.chat_ref(chat_id).cloned() {
            let candidate = replace_empty_chat_id
                .filter(|src| {
                    self.can_replace_empty_chat(src, &existing.chat_id, &existing.workspace_id)
                })
                .cloned();

            let Some(source_id) = candidate else {
                self.activate_existing_chat_discarding_empty(&existing, None, cx);
                return Task::ready(Ok(existing));
            };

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
                        .chat_ref(&target_id)
                        .cloned()
                        .context("conversation not found")?;
                    let discard = db_is_empty.then_some(&source_id).filter(|src| {
                        this.can_replace_empty_chat(src, &target.chat_id, &target.workspace_id)
                    });
                    this.activate_existing_chat_discarding_empty(&target, discard, cx);

                    Ok(target)
                })?
            });
        }

        let bridge = self.runtime.clone();
        let chat_id = chat_id.clone();
        let replace_source = replace_empty_chat_id
            .filter(|src| *src != &chat_id && self.has_open_chat(src))
            .cloned();
        let replace_persisted = replace_source
            .as_ref()
            .is_some_and(|src| self.is_chat_persisted(src));

        cx.spawn(async move |this, cx| {
            let db_check = replace_source.as_ref().filter(|_| replace_persisted);
            let (record, db_empty) = bridge
                .reopen_chat_tab_with_empty_check(&chat_id, db_check)
                .await?;
            let record = record.context("conversation not found")?;

            let source_empty = if replace_persisted {
                db_empty
            } else {
                replace_source.is_some()
            };

            this.update(cx, |this, cx| {
                let replace_id = replace_source.as_ref().filter(|src| {
                    source_empty
                        && this.can_replace_empty_chat(src, &record.chat_id, &record.workspace_id)
                });
                Ok(this.apply_reopened_chat(record, replace_id, cx))
            })?
        })
    }

    fn can_replace_empty_chat(
        &self,
        source_id: &ChatId,
        target_id: &ChatId,
        target_ws: &WorkspaceId,
    ) -> bool {
        if source_id == target_id {
            return false;
        }

        let Some(src) = self.chat_ref(source_id) else {
            return false;
        };

        if &src.workspace_id != target_ws {
            return false;
        }

        let input = EmptyChatDispositionInput {
            has_content: src.has_content(),
            has_custom_title: src.has_custom_title,
            pinned: src.pinned,
            is_working: src.phase.is_working(),
            has_live_items: self.runtime.chat_has_live_items(source_id),
            has_draft: self.drafts.get(source_id).is_some_and(|d| !d.is_empty()),
            has_side_chats: self
                .rp
                .panels
                .get(source_id)
                .is_some_and(|p| !p.side_chats.is_empty()),
        };

        resolve_empty_chat_disposition(input, true) == EmptyChatDisposition::ReplaceInPlace
    }

    fn retire_replaced_empty_chat(
        &mut self,
        source_id: &ChatId,
        target_id: &ChatId,
        source_persisted: bool,
        cx: &mut Context<Self>,
    ) {
        if source_persisted {
            self.runtime.delete_chat_record(source_id, cx);
        } else {
            self.runtime.discard_unpersisted_chat(source_id, cx);
        }

        self.teardown_chat_shell_state(source_id, ChatTeardown::ReplaceWith(target_id), cx);
    }

    fn activate_existing_chat_discarding_empty(
        &mut self,
        existing: &ChatSummary,
        discard_empty_id: Option<&ChatId>,
        cx: &mut Context<Self>,
    ) {
        let Some(source_id) = discard_empty_id else {
            if existing.hibernated {
                self.resume_chat(&existing.chat_id, cx);
            } else {
                self.select_chat(&existing.chat_id, cx);
            }

            return;
        };

        if let Some((source_ws, persisted)) = self
            .chat_ref(source_id)
            .map(|c| (c.workspace_id.clone(), c.persisted))
        {
            self.retire_replaced_empty_chat(source_id, &existing.chat_id, persisted, cx);
            self.chats.retain(|c| &c.chat_id != source_id);
            self.sync_workspace_tab_order_for(&source_ws);
        }

        if existing.hibernated {
            self.resume_chat_inner(&existing.chat_id, true, cx);
            return;
        }

        self.activate_selection(
            ActiveTarget::Chat(existing.workspace_id.clone(), existing.chat_id.clone()),
            false,
            UnreadClear::Always,
            Some(PersistLayout::WithTabOrder),
            cx,
        );

        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);
    }

    fn apply_reopened_chat(
        &mut self,
        record: ChatRecord,
        replace_empty_id: Option<&ChatId>,
        cx: &mut Context<Self>,
    ) -> ChatSummary {
        if let Some(existing) = self.chat_ref(&record.chat_id).cloned() {
            let discard = replace_empty_id.filter(|src| {
                self.can_replace_empty_chat(src, &existing.chat_id, &existing.workspace_id)
            });
            self.activate_existing_chat_discarding_empty(&existing, discard, cx);
            return existing;
        }

        let summary = ChatSummary::from(record);

        let Some(source_id) = replace_empty_id else {
            return self.insert_and_activate_chat(summary, cx);
        };
        let Some(pos) = self.chats.iter().position(|c| &c.chat_id == source_id) else {
            return self.insert_and_activate_chat(summary, cx);
        };

        let persisted = self.chats[pos].persisted;
        self.retire_replaced_empty_chat(source_id, &summary.chat_id, persisted, cx);
        self.chats[pos] = summary.clone();
        self.uncollapse_workspace(&summary.workspace_id);

        self.replace_workspace_tab_key(
            &summary.workspace_id,
            &chat_tab_order_key(source_id),
            chat_tab_order_key(&summary.chat_id),
        );

        self.sync_workspace_tab_order_for(&summary.workspace_id);

        self.activate_selection(
            ActiveTarget::Chat(summary.workspace_id.clone(), summary.chat_id.clone()),
            false,
            UnreadClear::None,
            Some(PersistLayout::WithSidebar),
            cx,
        );

        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);

        summary
    }

    pub fn delete_chat(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) -> Result<()> {
        self.close_or_delete_in_runtime(chat_id, true, cx);
        self.finish_chat_removal(chat_id, ChatTeardown::Delete, cx);

        Ok(())
    }

    #[cfg(test)]
    pub fn set_chat_external_update(
        &mut self,
        chat_id: &ChatId,
        has_update: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(chat) = self.chat_mut(chat_id)
            && chat.has_external_update != has_update
        {
            chat.has_external_update = has_update;
            self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);
        }
    }

    pub fn open_awake_chat_ids(&self) -> Vec<ChatId> {
        self.chats
            .iter()
            .filter(|c| !c.hibernated)
            .map(|c| c.chat_id.clone())
            .collect()
    }

    /// Merges background External Sync disk status checks into store state with diff guarding.
    pub fn apply_external_sync_statuses(
        &mut self,
        statuses: Vec<ExternalChatSyncStatus>,
        cx: &mut Context<Self>,
    ) {
        if !self.cfg.prefs.monitor_external_session_changes {
            return;
        }

        let mut changed = false;

        for status in statuses {
            let chat_id = status.chat_id.clone();
            let has_update = status.status == ExternalChatSyncState::Modified;

            if self.external_sync_statuses.get(&chat_id) != Some(&status) {
                self.external_sync_statuses.insert(chat_id.clone(), status);
                changed = true;
            }

            if let Some(chat) = self.chat_mut(&chat_id)
                && chat.has_external_update != has_update
            {
                chat.has_external_update = has_update;
                changed = true;
            }
        }

        self.notify_if(
            changed,
            StateChange::CHATS_CATALOG.union(StateChange::FEED),
            cx,
        );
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

        if let Some(chat) = self.chat_mut(chat_id)
            && chat.has_external_update
        {
            chat.has_external_update = false;
            changed = true;
        }

        changed
    }

    /// Clears a stale `Modified` external sync banner and sidebar dot when a local turn starts.
    pub fn clear_external_sync_modified(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        let changed = self.apply_clear_external_sync_modified_mut(chat_id);
        self.notify_if(
            changed,
            StateChange::CHATS_CATALOG.union(StateChange::FEED),
            cx,
        );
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
            .filter(|r| r.lifecycle == ChatLifecycle::Open)
            .collect();

        if open_records.is_empty() && activate_chat_id.is_none() {
            return;
        }

        let mut affected_workspaces = HashSet::new();

        for record in open_records {
            let summary = ChatSummary::from(record);
            affected_workspaces.insert(summary.workspace_id.clone());
            self.external_sync_statuses.remove(&summary.chat_id);

            if let Some(existing) = self.chat_mut(&summary.chat_id) {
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
            && let Some(target) = self.chat_ref(target_id).cloned()
        {
            self.uncollapse_workspace(&target.workspace_id);

            self.activate_selection(
                ActiveTarget::Chat(target.workspace_id, target.chat_id),
                true,
                UnreadClear::None,
                None,
                cx,
            );
        }

        self.persist_active_selection(PersistLayout::WithSidebar);
        self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);
    }

    fn destroy_chat_drawers(&mut self, chat_id: &ChatId) {
        let drawer_ids: Vec<TerminalId> = self
            .terminals
            .iter()
            .filter(|t| t.drawer_chat_id() == Some(chat_id))
            .map(|t| t.id.clone())
            .collect();

        for id in drawer_ids {
            self.shutdown_and_delete_terminal(&id);
        }
    }

    fn rebind_or_destroy_chat_drawers(&mut self, from_id: &ChatId, to_id: &ChatId) {
        if self.chat_drawer(from_id).is_none() {
            return;
        }

        if self.chat_drawer(to_id).is_some() {
            self.destroy_chat_drawers(from_id);
            return;
        }

        // Materialize the destination chat first when rebinding a persisted terminal drawer FK.
        self.ensure_chat_persisted(to_id);
        self.runtime.rebind_chat_drawer(from_id, to_id);

        for term in &mut self.terminals {
            if let TerminalPlacement::ChatDrawer { chat_id, .. } = &mut term.placement
                && chat_id == from_id
            {
                *chat_id = to_id.clone();
                term.updated_at_ms = now_ms();
            }
        }
    }

    fn remove_open_chat_from_shell(
        &mut self,
        chat_id: &ChatId,
        mode: ChatTeardown<'_>,
        cx: &mut Context<Self>,
    ) {
        let ws_id = self.chat_ref(chat_id).map(|c| c.workspace_id.clone());
        self.teardown_chat_shell_state(chat_id, mode, cx);
        self.chats.retain(|c| &c.chat_id != chat_id);

        if let Some(ws_id) = &ws_id {
            self.sync_workspace_tab_order_for(ws_id);
        }

        if self.sel.chat_id.as_ref() == Some(chat_id) {
            self.select_replacement_tab_after_close(ws_id.as_ref(), cx);
        }
    }

    pub(super) fn prepend_workspace_tab_key(&mut self, workspace_id: &WorkspaceId, key: String) {
        let entry = self
            .layout
            .tab_order
            .entry(workspace_id.clone())
            .or_default();
        entry.retain(|item| item != &key);
        entry.insert(0, key);
        self.sync_workspace_tab_order_for(workspace_id);
    }

    pub(super) fn replace_workspace_tab_key(
        &mut self,
        workspace_id: &WorkspaceId,
        old_key: &str,
        new_key: String,
    ) {
        if let Some(entries) = self.layout.tab_order.get_mut(workspace_id)
            && let Some(slot) = entries.iter_mut().find(|item| item.as_str() == old_key)
        {
            *slot = new_key;
        }
    }

    pub(super) fn sync_workspace_tab_order_for(&mut self, workspace_id: &WorkspaceId) {
        self.layout
            .tab_order
            .entry(workspace_id.clone())
            .or_default();

        apply_workspace_tab_order(
            &mut self.chats,
            &self.terminals,
            &self.workspaces,
            &mut self.layout.tab_order,
        );
    }

    fn is_tab_pinned(&self, tab: &WorkspaceTabRef) -> bool {
        match tab {
            WorkspaceTabRef::Chat(id) => self.chat_ref(id).is_some_and(|c| c.pinned),
            WorkspaceTabRef::Terminal(_) => false,
        }
    }

    pub(super) fn apply_fallback_selection(
        &mut self,
        preferred_workspace: Option<&WorkspaceId>,
        chat_unread_clear: UnreadClear,
        cx: Option<&App>,
    ) -> Option<FallbackActiveTarget> {
        let fallback = resolve_fallback_active_target(
            preferred_workspace,
            &self.workspaces,
            &self.bot_home_workspaces,
            &self.layout.tab_order,
            &self.chats,
            &self.terminals,
        );

        match &fallback {
            Some(target) => {
                let unread_clear = match target {
                    FallbackActiveTarget::Chat(_, _) => chat_unread_clear,
                    FallbackActiveTarget::Workspace(_) | FallbackActiveTarget::Terminal(_, _) => {
                        UnreadClear::None
                    }
                };

                self.activate_selection_inner(target.clone().into(), false, unread_clear, None, cx);
            }
            None => {
                self.sel.workspace_id = None;
                self.sel.chat_id = None;
                self.sel.terminal_id = None;
            }
        }

        fallback
    }

    pub(super) fn select_replacement_tab_after_close(
        &mut self,
        preferred_workspace: Option<&WorkspaceId>,
        cx: &App,
    ) {
        self.apply_fallback_selection(preferred_workspace, UnreadClear::IfForeground, Some(cx));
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
        let (src_key, dst_key) = (source.order_key(), target.order_key());

        let Some(entries) = self.layout.tab_order.get_mut(workspace_id) else {
            return;
        };
        let Some(src_idx) = entries.iter().position(|e| e == &src_key) else {
            return;
        };
        let Some(dst_idx) = entries.iter().position(|e| e == &dst_key) else {
            return;
        };

        let moved = entries.remove(src_idx);
        entries.insert(dst_idx, moved);
        self.sync_workspace_tab_order_for(workspace_id);
        self.persist_tab_order_and_notify_layout(cx);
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
        let changed = self.apply_chat_phase_mut(chat_id, phase, approval_subagent_label, cx);
        self.notify_if(changed, StateChange::FEED, cx);
    }

    fn apply_chat_phase_mut(
        &mut self,
        chat_id: &ChatId,
        phase: ChatPhase,
        approval_subagent_label: Option<&str>,
        cx: &mut Context<Self>,
    ) -> bool {
        let is_foreground = self.host.visible
            && self.host.active
            && self.sel.surface == ActiveSurface::Workspace
            && self.sel.terminal_id.is_none()
            && self.sel.chat_id.as_ref() == Some(chat_id);

        let Some(chat) = self.chat_mut(chat_id) else {
            return false;
        };

        if chat.phase == phase {
            return false;
        }

        let prev_phase = chat.phase;
        let raw_title = chat.title.clone();
        let latest_preview = chat.activity.latest_preview.clone();
        let pending_blocker = chat.activity.pending_blocker_title.clone();
        chat.phase = phase;

        if !is_foreground
            && (phase == ChatPhase::Error
                || (matches!(
                    prev_phase,
                    ChatPhase::Prompting | ChatPhase::AwaitingPermission
                ) && phase == ChatPhase::Ready))
        {
            chat.activity.has_unread = true;
        }

        let prefs = &self.cfg.prefs;

        if let Some(ty) = evaluate_phase_notification(PhaseNotificationInput {
            prev_phase,
            next_phase: phase,
            is_foreground_chat: is_foreground,
            notify_on_turn_complete: prefs.notify_on_turn_complete,
            notify_on_approval: prefs.notify_on_approval,
        }) {
            let raw_detail = match ty {
                DesktopNotificationType::TurnComplete => latest_preview.as_deref(),
                DesktopNotificationType::ApprovalNeeded => pending_blocker.as_deref(),
            };

            let detail = prefs
                .notify_show_output_preview
                .then_some(raw_detail)
                .flatten();
            let (title, body) =
                format_phase_notification(ty, &raw_title, detail, approval_subagent_label, cx);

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
        let Some(chat) = self.chat_mut(chat_id) else {
            return false;
        };

        // Preserve unread flag until cleared via `mark_chat_read` or `select_chat`.
        activity.has_unread |= chat.activity.has_unread;

        if chat.activity == activity {
            return false;
        }

        chat.activity = activity;

        true
    }

    /// Updates a chat's aggregated live activity while preserving unread state.
    pub fn sync_chat_activity(
        &mut self,
        chat_id: &ChatId,
        activity: ChatActivitySummary,
        cx: &mut Context<Self>,
    ) {
        let changed = self.apply_chat_activity_mut(chat_id, activity);
        self.notify_if(changed, StateChange::FEED, cx);
    }

    /// Clears the unread indicator on `chat_id`.
    pub fn mark_chat_read(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        #[cfg(not(test))]
        dismiss_os_notification(chat_id, cx);

        if let Some(chat) = self.chat_mut(chat_id)
            && chat.activity.has_unread
        {
            chat.activity.has_unread = false;
            self.notify_changed(StateChange::FEED, cx);
        }
    }

    /// Consumes a queued background harness warm-up marker for a resumed chat.
    pub fn take_pending_warm_chat(&mut self, chat_id: &ChatId) -> bool {
        self.pending.warm_chats.remove(chat_id)
    }

    fn dispatch_desktop_notification(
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
        submit_os_notification(notification, cx);

        #[cfg(test)]
        let _ = (notification, cx);
    }

    fn apply_chat_title_mut(&mut self, chat_id: &ChatId, title: &str) -> bool {
        let trimmed = title.trim();

        let Some(chat) = self.chat_mut(chat_id) else {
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
        let changed = self.apply_chat_title_mut(chat_id, &title);
        self.notify_if(
            changed,
            StateChange::CHATS_CATALOG.union(StateChange::FEED),
            cx,
        );
    }

    fn apply_chat_updated_at_mut(&mut self, chat_id: &ChatId, updated_at_ms: u64) -> bool {
        if updated_at_ms == 0 {
            return false;
        }

        let Some(chat) = self.chat_mut(chat_id) else {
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
        self.chat_mut(chat_id)
            .is_some_and(|chat| chat.last_activity_at_ms.take().is_some())
    }

    /// Clears a chat's last-activity timestamp when its transcript becomes empty again.
    pub fn clear_chat_last_activity(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        let changed = self.apply_clear_chat_last_activity_mut(chat_id);
        self.notify_if(changed, StateChange::FEED, cx);
    }

    /// Advances a chat's last-activity timestamp monotonically when newer messages arrive.
    pub fn sync_chat_updated_at(
        &mut self,
        chat_id: &ChatId,
        updated_at_ms: u64,
        cx: &mut Context<Self>,
    ) {
        let changed = self.apply_chat_updated_at_mut(chat_id, updated_at_ms);
        self.notify_if(changed, StateChange::FEED, cx);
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
            FieldPatch::Set(ts) => changed |= self.apply_chat_updated_at_mut(chat_id, ts),
            FieldPatch::Clear => changed |= self.apply_clear_chat_last_activity_mut(chat_id),
            FieldPatch::Unchanged => {}
        }

        if let Some((phase, approval_label)) = phase_update {
            changed |= self.apply_chat_phase_mut(chat_id, phase, approval_label, cx);

            if phase.is_working() {
                changed |= self.apply_clear_external_sync_modified_mut(chat_id);
            }
        }

        let title_changed = title_update.is_some_and(|t| self.apply_chat_title_mut(chat_id, t));

        let mask = if title_changed {
            StateChange::FEED.union(StateChange::CHATS_CATALOG)
        } else {
            StateChange::FEED
        };

        self.notify_if(changed || title_changed, mask, cx);
    }

    pub fn switch_chat_provider(
        &mut self,
        chat_id: &ChatId,
        provider_id: &ProviderId,
        cx: &mut Context<Self>,
    ) -> Result<bool> {
        let Some(pos) = self.chats.iter().position(|c| &c.chat_id == chat_id) else {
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
