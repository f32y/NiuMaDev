//! Desktop `HostEvent` subscription and idempotent state reconciliation.
//!
//! Subscribes `AppState` to `ChatRuntime::subscribe_host_events()` once the runtime is ready
//! so mutations initiated by mobile/web remote clients, bots, or automations stay in sync
//! with the desktop shell without duplicating redraws for desktop-originated writes.

use std::collections::BTreeMap;
use std::future::Future;

use gpui::Context;
use nmd_base::id::{ChatId, ProviderId};
use nmd_chat::host_events::HostEvent;
use nmd_protocol::provider::DiscoveredProviderModel;
use nmd_protocol::workspace::{ChatLifecycle, ChatType};
use nmd_storage::provider::{ProviderConfig, ProviderEnvVar};
use nmd_storage::records::{ChatRecord, WorkspaceConfig};
use tokio::sync::broadcast::error::RecvError;

use super::models::{ActiveSurface, ChatSummary, partition_pinned_first};
use super::right_panel::{AuxTabId, SideChatEntry};
use super::{AppState, ChatTeardown, StateChange, UnreadClear};

fn merge_main_chat(existing: &mut ChatSummary, incoming: ChatSummary) -> bool {
    let same = existing.persisted
        && (
            &existing.workspace_id,
            &existing.provider_id,
            existing.provider_type,
        ) == (
            &incoming.workspace_id,
            &incoming.provider_id,
            incoming.provider_type,
        )
        && (
            &existing.cwd,
            &existing.auto_title,
            &existing.title,
            existing.has_custom_title,
        ) == (
            &incoming.cwd,
            &incoming.auto_title,
            &incoming.title,
            incoming.has_custom_title,
        )
        && (existing.hibernated, existing.pinned, &existing.bot_id)
            == (incoming.hibernated, incoming.pinned, &incoming.bot_id)
        && (
            &existing.last_mode_id,
            &existing.last_model_id,
            &existing.last_thought_level,
        ) == (
            &incoming.last_mode_id,
            &incoming.last_model_id,
            &incoming.last_thought_level,
        );

    if same {
        return false;
    }

    existing.workspace_id = incoming.workspace_id;
    existing.provider_id = incoming.provider_id;
    existing.provider_type = incoming.provider_type;
    existing.cwd = incoming.cwd;
    existing.auto_title = incoming.auto_title;
    existing.title = incoming.title;
    existing.has_custom_title = incoming.has_custom_title;
    existing.hibernated = incoming.hibernated;
    existing.pinned = incoming.pinned;
    existing.last_mode_id = incoming.last_mode_id;
    existing.last_model_id = incoming.last_model_id;
    existing.last_thought_level = incoming.last_thought_level;
    existing.updated_at_ms = existing.updated_at_ms.max(incoming.updated_at_ms);

    existing.last_activity_at_ms =
        match (existing.last_activity_at_ms, incoming.last_activity_at_ms) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };

    existing.bot_id = incoming.bot_id;
    existing.persisted = true;

    true
}

impl AppState {
    pub(super) fn start_host_event_watcher(&mut self, cx: &mut Context<Self>) {
        let Some(mut rx) = self.runtime.subscribe_host_events() else {
            return;
        };

        self.pending.host_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let alive = match rx.recv().await {
                    Ok(event) => this
                        .update(cx, |s, cx| s.handle_host_event(event, cx))
                        .is_ok(),
                    Err(RecvError::Lagged(_)) => this
                        .update(cx, |s, cx| {
                            s.reload_workspaces_from_runtime(cx);
                            s.reload_providers_from_runtime(cx);
                        })
                        .is_ok(),
                    Err(RecvError::Closed) => false,
                };

                if !alive {
                    break;
                }
            }
        }));
    }

    fn handle_host_event(&mut self, event: HostEvent, cx: &mut Context<Self>) {
        match event {
            HostEvent::WorkspacesChanged => self.reload_workspaces_from_runtime(cx),
            HostEvent::ProvidersChanged => self.reload_providers_from_runtime(cx),
            HostEvent::ProviderStatus(snapshot) => self.apply_provider_status(*snapshot, cx),
            HostEvent::ChatSummaryChanged { chat_id } => {
                let fut = self.runtime.load_chat_record(chat_id.clone(), cx);
                Self::spawn_reconcile(fut, cx, move |s, rec, cx| {
                    s.reconcile_chat_record(&chat_id, rec, cx);
                });
            }
            HostEvent::ChatDeleted { chat_id } => self.reconcile_chat_deleted(&chat_id, cx),
            HostEvent::ProviderQuotas(_)
            | HostEvent::TurnSettled { .. }
            | HostEvent::Attention(_) => {}
        }
    }

    fn spawn_reconcile<T, E>(
        fut: impl Future<Output = Result<T, E>> + 'static,
        cx: &mut Context<Self>,
        apply: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) {
        cx.spawn(async move |this, cx| {
            if let Ok(value) = fut.await {
                let _ = this.update(cx, |store, cx| apply(store, value, cx));
            }
        })
        .detach();
    }

    fn reload_workspaces_from_runtime(&mut self, cx: &mut Context<Self>) {
        let fut = self.runtime.load_workspaces_snapshot(cx);

        Self::spawn_reconcile(fut, cx, |s, snap, cx| {
            s.reconcile_workspaces_snapshot(
                snap.workspaces,
                snap.bot_home_workspaces,
                snap.removed_workspaces,
                cx,
            );
        });
    }

    fn reload_providers_from_runtime(&mut self, cx: &mut Context<Self>) {
        let fut = self.runtime.load_providers_snapshot(cx);
        Self::spawn_reconcile(fut, cx, |s, snap, cx| {
            s.reconcile_providers_snapshot(snap.providers, snap.global_env, snap.model_caches, cx);
        });
    }

    fn reconcile_workspaces_snapshot(
        &mut self,
        mut workspaces: Vec<WorkspaceConfig>,
        bot_home_workspaces: Vec<WorkspaceConfig>,
        removed_workspaces: Vec<WorkspaceConfig>,
        cx: &mut Context<Self>,
    ) {
        partition_pinned_first(&mut workspaces, |ws| ws.pinned);

        let workspaces_changed = self.workspaces != workspaces;
        let bot_homes_changed = self.bot_home_workspaces != bot_home_workspaces;
        let removed_changed = self.removed_workspaces != removed_workspaces;

        if !workspaces_changed && !bot_homes_changed && !removed_changed {
            return;
        }

        self.workspaces = workspaces;
        self.bot_home_workspaces = bot_home_workspaces;
        self.removed_workspaces = removed_workspaces;

        if let Some(active_id) = self.sel.workspace_id.as_ref()
            && self.workspace_by_id(active_id).is_none()
        {
            self.sel.workspace_id = self.workspaces.first().map(|ws| ws.id.clone());
        }

        let mut change = StateChange::EMPTY;

        if workspaces_changed || removed_changed {
            change = change.union(StateChange::SETTINGS).union(StateChange::FEED);
        }

        if bot_homes_changed {
            change = change.union(StateChange::BOTS);
        }

        self.notify_if(!change.is_empty(), change, cx);
    }

    fn reconcile_providers_snapshot(
        &mut self,
        providers: Vec<ProviderConfig>,
        global_env: Vec<ProviderEnvVar>,
        model_caches: BTreeMap<ProviderId, Vec<DiscoveredProviderModel>>,
        cx: &mut Context<Self>,
    ) {
        let providers_changed = self.cfg.providers != providers;
        let env_changed = self.cfg.global_env != global_env;
        let caches_changed = self.cfg.model_caches != model_caches;

        if !providers_changed && !env_changed && !caches_changed {
            return;
        }

        self.cfg.providers = providers;
        self.cfg.global_env = global_env;
        self.cfg.model_caches = model_caches;

        if providers_changed || caches_changed {
            self.bump_providers_and_sync_quota(None, cx);
        }

        self.notify_changed(StateChange::SETTINGS, cx);
    }

    fn reconcile_chat_record(
        &mut self,
        chat_id: &ChatId,
        record: Option<ChatRecord>,
        cx: &mut Context<Self>,
    ) {
        let Some(record) = record.filter(|rec| rec.lifecycle == ChatLifecycle::Open) else {
            self.reconcile_chat_deleted(chat_id, cx);
            return;
        };

        match record.chat_type {
            ChatType::Main => {
                let incoming = ChatSummary::from(record);

                let changed = if let Some(existing) = self.chat_mut(chat_id) {
                    merge_main_chat(existing, incoming)
                } else {
                    self.chats.push(incoming);
                    true
                };

                self.notify_if(
                    changed,
                    StateChange::CHATS_CATALOG.union(StateChange::FEED),
                    cx,
                );
            }
            ChatType::Side => {
                let Some(parent_id) = record.parent_chat_id.clone() else {
                    return;
                };
                let Some(panel) = self.rp.panels.get_mut(&parent_id) else {
                    return;
                };

                let entry = SideChatEntry::from_record(record, &parent_id);

                if let Some(existing) = panel.side_chats.iter_mut().find(|i| &i.chat_id == chat_id)
                {
                    if (
                        &existing.title,
                        &existing.custom_title,
                        &existing.provider_id,
                        existing.provider_type,
                        existing.updated_at_ms,
                    ) == (
                        &entry.title,
                        &entry.custom_title,
                        &entry.provider_id,
                        entry.provider_type,
                        entry.updated_at_ms,
                    ) {
                        return;
                    }

                    existing.title = entry.title;
                    existing.custom_title = entry.custom_title;
                    existing.provider_id = entry.provider_id;
                    existing.provider_type = entry.provider_type;
                    existing.updated_at_ms = entry.updated_at_ms;
                } else {
                    panel.side_chats.push(entry);
                }

                self.notify_right_panel_only(cx);
            }
        }
    }

    fn reconcile_chat_deleted(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        let mut main_removed = false;

        if let Some(idx) = self.chats.iter().position(|c| &c.chat_id == chat_id) {
            let workspace_id = self.chats.remove(idx).workspace_id;
            self.teardown_chat_shell_state(chat_id, ChatTeardown::Delete, cx);
            self.sync_workspace_tab_order_for(&workspace_id);

            if self.sel.chat_id.as_ref() == Some(chat_id) {
                let prev_surface = self.sel.surface;

                let unread_clear = if prev_surface == ActiveSurface::Workspace {
                    UnreadClear::IfForeground
                } else {
                    UnreadClear::None
                };

                self.apply_fallback_selection(Some(&workspace_id), unread_clear, Some(cx));
                self.sel.surface = prev_surface;
            }

            main_removed = true;
        }

        let side_tab = AuxTabId::SideChat(chat_id.clone());

        let side_removed = self.rp.panels.values_mut().fold(false, |changed, panel| {
            let before = panel.side_chats.len();
            panel.side_chats.retain(|e| &e.chat_id != chat_id);
            changed | panel.remove_open_tab(&side_tab) | (panel.side_chats.len() != before)
        });

        if main_removed {
            self.notify_changed(
                StateChange::CHATS_CATALOG
                    .union(StateChange::FEED)
                    .union(StateChange::LAYOUT),
                cx,
            );
        } else if side_removed {
            self.notify_right_panel_only(cx);
        }
    }
}
