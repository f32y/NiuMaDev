//! Isolated Bot domain state, watch subscriptions, and Bot chat navigation helpers on `AppState`.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use gpui::Context;
use nmd_base::id::{BotId, ChatId, WorkspaceId};
use nmd_chat_ui::release_chat_html_previews;
use nmd_protocol::bot::{BotAutomationsSnapshot, BotCatalogSnapshot, BotItemsSnapshot, BotSummary};
use nmd_storage::records::{ChatRecord, WorkspaceConfig};

use super::models::{ActiveSurface, ChatSummary};
use super::right_panel::AuxTabId;
use super::{AppState, StateChange};

impl AppState {
    /// Monotonic revision incremented only when `BotCatalogSnapshot` or Bot Home workspaces change.
    pub fn bots_revision(&self) -> u64 {
        self.bots_revision
    }

    /// Monotonic revision incremented only when `BotItemsSnapshot` changes.
    pub fn bot_items_revision(&self) -> u64 {
        self.bot_items_revision
    }

    /// Monotonic revision incremented only when `BotAutomationsSnapshot` changes.
    pub fn bot_automations_revision(&self) -> u64 {
        self.bot_automations_revision
    }

    pub fn bot_catalog(&self) -> &Arc<BotCatalogSnapshot> {
        &self.bot_catalog
    }

    pub fn bot_items(&self) -> &Arc<BotItemsSnapshot> {
        &self.bot_items
    }

    pub fn bot_automations(&self) -> &Arc<BotAutomationsSnapshot> {
        &self.bot_automations
    }

    pub fn bot_summary(&self, bot_id: &BotId) -> Option<&BotSummary> {
        self.bot_catalog
            .bots
            .iter()
            .find(|summary| &summary.bot.id == bot_id)
    }

    pub fn bot_by_workspace_id(&self, workspace_id: &WorkspaceId) -> Option<&BotSummary> {
        self.bot_catalog
            .bots
            .iter()
            .find(|summary| &summary.bot.workspace_id == workspace_id)
    }

    pub fn is_bot_home_workspace(&self, workspace_id: &WorkspaceId) -> bool {
        self.bot_home_workspaces
            .iter()
            .any(|ws| &ws.id == workspace_id)
            || self.bot_by_workspace_id(workspace_id).is_some()
    }

    pub fn chat_bot_id(&self, chat_id: &ChatId) -> Option<BotId> {
        let chat = self.chats.iter().find(|chat| &chat.chat_id == chat_id)?;

        if let Some(bot_id) = &chat.bot_id {
            return Some(bot_id.clone());
        }

        self.bot_home_workspaces
            .iter()
            .find(|ws| ws.id == chat.workspace_id)
            .and_then(|ws| ws.bot_id.clone())
            .or_else(|| {
                self.bot_by_workspace_id(&chat.workspace_id)
                    .map(|summary| summary.bot.id.clone())
            })
    }

    pub fn bot_home_dir(&self, bot_id: &BotId) -> Option<PathBuf> {
        if let Some(ws) = self
            .bot_home_workspaces
            .iter()
            .find(|ws| ws.bot_id.as_ref() == Some(bot_id))
            && !ws.root_path.trim().is_empty()
        {
            return Some(PathBuf::from(&ws.root_path));
        }

        let summary = self.bot_summary(bot_id)?;

        self.runtime.bot_home_dir_for_slug(&summary.bot.slug)
    }

    /// Returns open main conversations belonging to `bot_id`, newest updated first.
    pub fn bot_chats(&self, bot_id: &BotId) -> Vec<&ChatSummary> {
        let workspace_id = self
            .bot_summary(bot_id)
            .map(|summary| &summary.bot.workspace_id)
            .or_else(|| {
                self.bot_home_workspaces
                    .iter()
                    .find(|ws| ws.bot_id.as_ref() == Some(bot_id))
                    .map(|ws| &ws.id)
            });

        let mut matched: Vec<&ChatSummary> = self
            .chats
            .iter()
            .filter(|chat| {
                chat.bot_id.as_ref() == Some(bot_id)
                    || workspace_id.is_some_and(|ws_id| &chat.workspace_id == ws_id)
            })
            .collect();

        matched.sort_by_key(|chat| Reverse(chat.updated_at_ms));

        matched
    }

    pub(super) fn notify_bots_only(&mut self, cx: &mut Context<Self>) {
        self.bots_revision = self.bots_revision.wrapping_add(1);

        if self.window_visible {
            cx.notify();
        }
    }

    pub(super) fn notify_bot_items_only(&mut self, cx: &mut Context<Self>) {
        self.bot_items_revision = self.bot_items_revision.wrapping_add(1);

        if self.window_visible {
            cx.notify();
        }
    }

    pub(super) fn notify_bot_automations_only(&mut self, cx: &mut Context<Self>) {
        self.bot_automations_revision = self.bot_automations_revision.wrapping_add(1);

        if self.window_visible {
            cx.notify();
        }
    }

    pub(crate) fn apply_bot_catalog(
        &mut self,
        next: Arc<BotCatalogSnapshot>,
        cx: &mut Context<Self>,
    ) {
        if *self.bot_catalog == *next {
            return;
        }

        let needs_ws_sync = next.bots.iter().any(|summary| {
            !self
                .bot_home_workspaces
                .iter()
                .any(|ws| ws.id == summary.bot.workspace_id)
        });

        self.bot_catalog = next;

        self.notify_bots_only(cx);

        if needs_ws_sync {
            self.refresh_bot_home_workspaces_async(cx);
        }
    }

    pub(crate) fn apply_bot_items(&mut self, next: Arc<BotItemsSnapshot>, cx: &mut Context<Self>) {
        if *self.bot_items == *next {
            return;
        }

        self.bot_items = next;

        self.notify_bot_items_only(cx);
    }

    pub(crate) fn apply_bot_automations(
        &mut self,
        next: Arc<BotAutomationsSnapshot>,
        cx: &mut Context<Self>,
    ) {
        if *self.bot_automations == *next {
            return;
        }

        let has_unknown_run_chat = next.recent_runs.iter().any(|run| {
            run.chat_id
                .as_ref()
                .is_some_and(|chat_id| !self.chats.iter().any(|chat| &chat.chat_id == chat_id))
        });

        self.bot_automations = next;

        self.notify_bot_automations_only(cx);

        if has_unknown_run_chat {
            self.refresh_bot_chats_async(cx);
        }
    }

    pub(super) fn start_bot_watchers(&mut self, cx: &mut Context<Self>) {
        let initial_catalog = self.runtime.bot_catalog_snapshot();
        let initial_items = self.runtime.bot_items_snapshot();
        let initial_automations = self.runtime.bot_automations_snapshot();

        if *self.bot_catalog != *initial_catalog {
            self.bot_catalog = initial_catalog;
            self.bots_revision = self.bots_revision.wrapping_add(1);
        }

        if *self.bot_items != *initial_items {
            self.bot_items = initial_items;
            self.bot_items_revision = self.bot_items_revision.wrapping_add(1);
        }

        if *self.bot_automations != *initial_automations {
            self.bot_automations = initial_automations;
            self.bot_automations_revision = self.bot_automations_revision.wrapping_add(1);
        }

        if let Some(mut catalog_rx) = self.runtime.subscribe_bot_catalog() {
            self.bot_catalog_watch_task = Some(cx.spawn(async move |this, cx| {
                loop {
                    if catalog_rx.changed().await.is_err() {
                        break;
                    }

                    let next = Arc::clone(&*catalog_rx.borrow_and_update());

                    let alive = this
                        .update(cx, |store, cx| {
                            store.apply_bot_catalog(next, cx);
                        })
                        .is_ok();

                    if !alive {
                        break;
                    }
                }
            }));
        }

        if let Some(mut items_rx) = self.runtime.subscribe_bot_items() {
            self.bot_items_watch_task = Some(cx.spawn(async move |this, cx| {
                loop {
                    if items_rx.changed().await.is_err() {
                        break;
                    }

                    let next = Arc::clone(&*items_rx.borrow_and_update());

                    let alive = this
                        .update(cx, |store, cx| {
                            store.apply_bot_items(next, cx);
                        })
                        .is_ok();

                    if !alive {
                        break;
                    }
                }
            }));
        }

        if let Some(mut automations_rx) = self.runtime.subscribe_bot_automations() {
            self.bot_automations_watch_task = Some(cx.spawn(async move |this, cx| {
                loop {
                    if automations_rx.changed().await.is_err() {
                        break;
                    }

                    let next = Arc::clone(&*automations_rx.borrow_and_update());

                    let alive = this
                        .update(cx, |store, cx| {
                            store.apply_bot_automations(next, cx);
                        })
                        .is_ok();

                    if !alive {
                        break;
                    }
                }
            }));
        }
    }

    pub fn upsert_bot_home_workspace(
        &mut self,
        workspace: WorkspaceConfig,
        cx: &mut Context<Self>,
    ) {
        if let Some(existing) = self
            .bot_home_workspaces
            .iter_mut()
            .find(|ws| ws.id == workspace.id)
        {
            if *existing == workspace {
                return;
            }

            *existing = workspace;
        } else {
            self.bot_home_workspaces.push(workspace);
        }

        self.notify_bots_only(cx);
    }

    fn refresh_bot_home_workspaces_async(&self, cx: &mut Context<Self>) {
        let fut = self.runtime.list_bot_home_workspaces(cx);

        cx.spawn(async move |this, cx| {
            let Ok(Ok(workspaces)) = Ok::<_, ()>(fut.await) else {
                return;
            };

            let _ = this.update(cx, |store, cx| {
                if store.bot_home_workspaces != workspaces {
                    store.bot_home_workspaces = workspaces;

                    store.notify_bots_only(cx);
                }
            });
        })
        .detach();
    }

    fn refresh_bot_chats_async(&self, cx: &mut Context<Self>) {
        let fut = self.runtime.list_bot_chats(cx);

        cx.spawn(async move |this, cx| {
            let Ok(records) = fut.await else {
                return;
            };

            let _ = this.update(cx, |store, cx| {
                let existing: HashSet<ChatId> =
                    store.chats.iter().map(|c| c.chat_id.clone()).collect();

                let mut added = false;

                for record in records {
                    if !existing.contains(&record.chat_id) {
                        store.chats.push(ChatSummary::from(record));

                        added = true;
                    }
                }

                if added {
                    store.notify_bots_only(cx);
                }
            });
        })
        .detach();
    }

    /// Registers a newly created or fetched Bot chat in store memory, optionally activating it
    /// and opening the Bot's right-panel tab.
    pub fn upsert_bot_chat_summary(
        &mut self,
        record: ChatRecord,
        select: bool,
        open_bot_panel: bool,
        cx: &mut Context<Self>,
    ) -> ChatSummary {
        let mut summary = ChatSummary::from(record);

        if summary.bot_id.is_none() {
            summary.bot_id = self
                .bot_home_workspaces
                .iter()
                .find(|ws| ws.id == summary.workspace_id)
                .and_then(|ws| ws.bot_id.clone())
                .or_else(|| {
                    self.bot_by_workspace_id(&summary.workspace_id)
                        .map(|bot| bot.bot.id.clone())
                });
        }

        let chat_id = summary.chat_id.clone();
        let workspace_id = summary.workspace_id.clone();
        let bot_id = summary.bot_id.clone();

        if let Some(existing) = self.chats.iter_mut().find(|c| c.chat_id == chat_id) {
            existing.title = summary.title.clone();
            existing.updated_at_ms = summary.updated_at_ms;
            existing.bot_id = bot_id.clone();
        } else {
            self.chats.insert(0, summary.clone());
        }

        if select {
            self.active_workspace_id = Some(workspace_id);
            self.active_chat_id = Some(chat_id.clone());
            self.active_terminal_id = None;
            self.active_surface = ActiveSurface::Workspace;
            self.last_evicted_chat_id = self.background_views.touch(chat_id.clone());

            self.nav_history.push(self.current_nav_target());
            self.persist_active_selection(false);

            if open_bot_panel && let Some(bot_id) = bot_id {
                self.open_bot_panel_tab_inner(&chat_id, bot_id, cx);
            }

            self.notify_changed(
                StateChange::CHATS_CATALOG
                    .union(StateChange::FEED)
                    .union(StateChange::BOTS),
                cx,
            );
        } else {
            self.notify_bots_only(cx);
        }

        summary
    }

    /// Cleans up in-memory state after a Bot and its associated chats have been deleted.
    pub fn remove_deleted_bot_state(
        &mut self,
        bot_id: &BotId,
        deleted_chat_ids: &[ChatId],
        cx: &mut Context<Self>,
    ) {
        let removed_ws_ids: HashSet<WorkspaceId> = self
            .bot_home_workspaces
            .iter()
            .filter(|ws| ws.bot_id.as_ref() == Some(bot_id))
            .map(|ws| ws.id.clone())
            .collect();

        self.bot_home_workspaces
            .retain(|ws| ws.bot_id.as_ref() != Some(bot_id));

        let deleted_set: HashSet<&ChatId> = deleted_chat_ids.iter().collect();

        let removed_chats: Vec<ChatId> = self
            .chats
            .iter()
            .filter(|chat| {
                deleted_set.contains(&chat.chat_id)
                    || chat.bot_id.as_ref() == Some(bot_id)
                    || removed_ws_ids.contains(&chat.workspace_id)
            })
            .map(|chat| chat.chat_id.clone())
            .collect();

        let removed_chat_set: HashSet<&ChatId> = removed_chats.iter().collect();

        self.chats
            .retain(|chat| !removed_chat_set.contains(&chat.chat_id));

        for chat_id in &removed_chats {
            release_chat_html_previews(chat_id, cx);

            self.drafts.remove(chat_id);
            self.cleanup_right_panel_for_chat(chat_id);
            self.background_views.remove(chat_id);
            self.nav_history.remove_chat(chat_id);
        }

        let bot_tab_id = AuxTabId::BotPanel(bot_id.clone());

        let mut right_panel_changed = false;

        for panel in self.right_panels.values_mut() {
            if panel.remove_open_tab(&bot_tab_id) {
                right_panel_changed = true;
            }
        }

        for ws_id in &removed_ws_ids {
            self.nav_history.remove_workspace(ws_id);
        }

        let active_was_removed = self
            .active_chat_id
            .as_ref()
            .is_some_and(|id| removed_chat_set.contains(id))
            || self
                .active_workspace_id
                .as_ref()
                .is_some_and(|ws_id| removed_ws_ids.contains(ws_id));

        if right_panel_changed {
            self.right_panel_revision = self.right_panel_revision.wrapping_add(1);
        }

        if active_was_removed {
            self.active_workspace_id = self.workspaces.first().map(|ws| ws.id.clone());
            self.active_terminal_id = None;

            self.active_chat_id = self.active_workspace_id.as_ref().and_then(|ws_id| {
                self.chats
                    .iter()
                    .find(|chat| &chat.workspace_id == ws_id)
                    .map(|chat| chat.chat_id.clone())
            });

            self.persist_active_selection(false);

            self.notify_changed(
                StateChange::CHATS_CATALOG
                    .union(StateChange::FEED)
                    .union(StateChange::BOTS),
                cx,
            );
        } else {
            self.notify_bots_only(cx);
        }
    }
}
