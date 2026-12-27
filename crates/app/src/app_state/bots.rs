//! Isolated Bot domain state, watch subscriptions, and Bot chat navigation helpers on `AppState`.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use gpui::Context;
use nmd_base::id::{BotId, ChatId, WorkspaceId};
use nmd_protocol::bot::{BotCatalogSnapshot, BotSummary};
use nmd_storage::records::{ChatRecord, WorkspaceConfig};

use crate::app_state::models::ChatSummary;
use crate::app_state::right_panel::AuxTabId;
use crate::app_state::stores::spawn_watch_loop;
use crate::app_state::{
    ActiveTarget, AppState, ChatTeardown, PersistLayout, StateChange, UnreadClear, bump,
    extend_unique,
};

impl AppState {
    /// Monotonic revision incremented only when `BotCatalogSnapshot` or Bot Home workspaces change.
    pub fn bots_revision(&self) -> u64 {
        self.revs.bots
    }

    pub fn bot_catalog(&self) -> &Arc<BotCatalogSnapshot> {
        &self.bot_catalog
    }

    pub fn bot_summary(&self, bot_id: &BotId) -> Option<&BotSummary> {
        self.bot_catalog.bots.iter().find(|s| &s.bot.id == bot_id)
    }

    pub fn bot_by_workspace_id(&self, workspace_id: &WorkspaceId) -> Option<&BotSummary> {
        self.bot_catalog
            .bots
            .iter()
            .find(|s| &s.bot.workspace_id == workspace_id)
    }

    fn bot_id_for_workspace(&self, workspace_id: &WorkspaceId) -> Option<BotId> {
        self.bot_home_workspaces
            .iter()
            .find(|ws| &ws.id == workspace_id)
            .and_then(|ws| ws.bot_id.clone())
            .or_else(|| {
                self.bot_by_workspace_id(workspace_id)
                    .map(|s| s.bot.id.clone())
            })
    }

    pub fn is_bot_home_workspace(&self, workspace_id: &WorkspaceId) -> bool {
        self.bot_home_workspaces
            .iter()
            .any(|ws| &ws.id == workspace_id)
            || self.bot_by_workspace_id(workspace_id).is_some()
    }

    pub fn chat_bot_id(&self, chat_id: &ChatId) -> Option<BotId> {
        let chat = self.chat_ref(chat_id)?;
        chat.bot_id
            .clone()
            .or_else(|| self.bot_id_for_workspace(&chat.workspace_id))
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

        self.runtime
            .bot_home_dir_for_slug(&self.bot_summary(bot_id)?.bot.slug)
    }

    /// Returns open main conversations belonging to `bot_id`, newest updated first.
    pub fn bot_chats(&self, bot_id: &BotId) -> Vec<&ChatSummary> {
        let workspace_id = self
            .bot_summary(bot_id)
            .map(|s| &s.bot.workspace_id)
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
        bump(&mut self.revs.bots);
        self.notify_if_visible(cx);
    }

    pub(crate) fn apply_bot_catalog(
        &mut self,
        next: Arc<BotCatalogSnapshot>,
        cx: &mut Context<Self>,
    ) {
        if *self.bot_catalog == *next {
            return;
        }

        let needs_ws_sync = next.bots.iter().any(|s| {
            !self
                .bot_home_workspaces
                .iter()
                .any(|ws| ws.id == s.bot.workspace_id)
        });

        self.bot_catalog = next;
        self.notify_bots_only(cx);

        if needs_ws_sync {
            let fut = self.runtime.call_runtime_flushed(cx, |rt| async move {
                rt.db().read(|db| db.list_bot_home_workspaces()).await
            });

            cx.spawn(async move |this, cx| {
                if let Ok(workspaces) = fut.await {
                    let _ = this.update(cx, |store, cx| {
                        if store.bot_home_workspaces != workspaces {
                            store.bot_home_workspaces = workspaces;
                            store.notify_bots_only(cx);
                        }
                    });
                }
            })
            .detach();
        }
    }

    pub(super) fn ensure_bot_run_chats_loaded(
        &self,
        run_chat_ids: &[ChatId],
        cx: &mut Context<Self>,
    ) {
        if !run_chat_ids.iter().any(|id| !self.has_open_chat(id)) {
            return;
        }

        let fut = self.runtime.list_bot_chats(cx);

        cx.spawn(async move |this, cx| {
            if let Ok(records) = fut.await {
                let _ = this.update(cx, |store, cx| {
                    let incoming = records.into_iter().map(ChatSummary::from);

                    if extend_unique(&mut store.chats, incoming, |c| c.chat_id.clone()) {
                        store.notify_bots_only(cx);
                    }
                });
            }
        })
        .detach();
    }

    pub(super) fn start_bot_watchers(&mut self, cx: &mut Context<Self>) {
        if let Some(svc) = self.runtime.bot_service() {
            let initial_catalog = svc.catalog_snapshot();

            if *self.bot_catalog != *initial_catalog {
                self.bot_catalog = initial_catalog;
                bump(&mut self.revs.bots);
            }

            self.pending.bot_task = Some(spawn_watch_loop(
                svc.subscribe_catalog(),
                cx,
                |store, next, cx| {
                    store.apply_bot_catalog(next, cx);
                },
            ));
        }

        let runtime = self.runtime.clone();
        self.stores
            .bot_items
            .update(cx, |store, cx| store.start_watcher(&runtime, cx));

        let app_weak = cx.weak_entity();
        self.stores
            .bot_automations
            .update(cx, |store, cx| store.start_watcher(&runtime, app_weak, cx));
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
            summary.bot_id = self.bot_id_for_workspace(&summary.workspace_id);
        }

        let chat_id = summary.chat_id.clone();
        let workspace_id = summary.workspace_id.clone();
        let bot_id = summary.bot_id.clone();

        if let Some(existing) = self.chat_mut(&chat_id) {
            existing.title = summary.title.clone();
            existing.updated_at_ms = summary.updated_at_ms;
            existing.bot_id = bot_id.clone();
        } else {
            self.chats.insert(0, summary.clone());
        }

        if select {
            self.activate_selection(
                ActiveTarget::Chat(workspace_id, chat_id.clone()),
                true,
                UnreadClear::None,
                Some(PersistLayout::Selection),
                cx,
            );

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
            self.teardown_chat_shell_state(chat_id, ChatTeardown::DeleteKeepDrawers, cx);
        }

        let bot_tab_id = AuxTabId::BotPanel(bot_id.clone());

        if self
            .rp
            .panels
            .values_mut()
            .fold(false, |changed, p| changed | p.remove_open_tab(&bot_tab_id))
        {
            bump(&mut self.revs.right_panel);
        }

        for ws_id in &removed_ws_ids {
            self.sel.nav.remove_workspace(ws_id);
        }

        let active_was_removed = self
            .sel
            .chat_id
            .as_ref()
            .is_some_and(|id| removed_chat_set.contains(id))
            || self
                .sel
                .workspace_id
                .as_ref()
                .is_some_and(|ws_id| removed_ws_ids.contains(ws_id));

        if active_was_removed {
            self.select_fallback_after_workspace_removal();
            self.persist_active_selection(PersistLayout::Selection);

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
