//! Desktop `HostEvent` subscription and idempotent state reconciliation.
//!
//! Subscribes `AppState` to `ChatRuntime::subscribe_host_events()` once the runtime is ready
//! so mutations initiated by mobile/web remote clients, bots, or automations stay in sync
//! with the desktop shell without duplicating redraws for desktop-originated writes.

use std::collections::BTreeMap;

use gpui::Context;
use nmd_base::id::{ChatId, ProviderId};
use nmd_chat::host_events::HostEvent;
use nmd_chat_ui::release_chat_html_previews;
use nmd_protocol::provider::DiscoveredProviderModel;
use nmd_protocol::workspace::{ChatLifecycle, ChatType};
use nmd_storage::provider::{ProviderConfig, ProviderEnvVar};
use nmd_storage::records::{ChatRecord, WorkspaceConfig};
use tokio::sync::broadcast::error::RecvError;

use super::models::{ChatSummary, partition_pinned_first};
use super::right_panel::{AuxTabId, SideChatEntry};
use super::{AppState, StateChange};

impl AppState {
    pub(super) fn start_host_event_watcher(&mut self, cx: &mut Context<Self>) {
        let Some(mut rx) = self.runtime.subscribe_host_events() else {
            return;
        };

        self.host_events_watch_task = Some(cx.spawn(async move |this, cx| {
            loop {
                match rx.recv().await {
                    Ok(event) => {
                        let alive = this
                            .update(cx, |store, cx| {
                                store.handle_host_event(event, cx);
                            })
                            .is_ok();

                        if !alive {
                            break;
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        let alive = this
                            .update(cx, |store, cx| {
                                store.reload_workspaces_from_runtime(cx);
                                store.reload_providers_from_runtime(cx);
                            })
                            .is_ok();

                        if !alive {
                            break;
                        }
                    }
                    Err(RecvError::Closed) => break,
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
                self.reload_chat_record_from_runtime(chat_id, cx);
            }
            HostEvent::ChatDeleted { chat_id } => {
                self.reconcile_chat_deleted(&chat_id, cx);
            }
            HostEvent::ProviderQuotas(_)
            | HostEvent::TurnSettled { .. }
            | HostEvent::Attention(_) => {}
        }
    }

    fn reload_workspaces_from_runtime(&mut self, cx: &mut Context<Self>) {
        let fut = self.runtime.load_workspaces_snapshot(cx);

        cx.spawn(async move |this, cx| {
            let Ok(snapshot) = fut.await else {
                return;
            };

            let _ = this.update(cx, |store, cx| {
                store.reconcile_workspaces_snapshot(
                    snapshot.workspaces,
                    snapshot.bot_home_workspaces,
                    snapshot.removed_workspaces,
                    cx,
                );
            });
        })
        .detach();
    }

    fn reload_providers_from_runtime(&mut self, cx: &mut Context<Self>) {
        let fut = self.runtime.load_providers_snapshot(cx);

        cx.spawn(async move |this, cx| {
            let Ok(snapshot) = fut.await else {
                return;
            };

            let _ = this.update(cx, |store, cx| {
                store.reconcile_providers_snapshot(
                    snapshot.providers,
                    snapshot.global_env,
                    snapshot.model_caches,
                    cx,
                );
            });
        })
        .detach();
    }

    fn reload_chat_record_from_runtime(&mut self, chat_id: ChatId, cx: &mut Context<Self>) {
        let fut = self.runtime.load_chat_record(chat_id.clone(), cx);

        cx.spawn(async move |this, cx| {
            let Ok(record) = fut.await else {
                return;
            };

            let _ = this.update(cx, |store, cx| {
                store.reconcile_chat_record(&chat_id, record, cx);
            });
        })
        .detach();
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

        if let Some(active_id) = self.active_workspace_id.clone()
            && !self.workspaces.iter().any(|ws| ws.id == active_id)
            && !self.bot_home_workspaces.iter().any(|ws| ws.id == active_id)
        {
            self.active_workspace_id = self.workspaces.first().map(|ws| ws.id.clone());
        }

        let mut change = StateChange::EMPTY;

        if workspaces_changed || removed_changed {
            change = change.union(StateChange::SETTINGS).union(StateChange::FEED);
        }
        if bot_homes_changed {
            change = change.union(StateChange::BOTS);
        }

        if !change.is_empty() {
            self.notify_changed(change, cx);
        }
    }

    fn reconcile_providers_snapshot(
        &mut self,
        providers: Vec<ProviderConfig>,
        global_env: Vec<ProviderEnvVar>,
        model_caches: BTreeMap<ProviderId, Vec<DiscoveredProviderModel>>,
        cx: &mut Context<Self>,
    ) {
        let providers_changed = self.providers != providers;
        let env_changed = self.global_env != global_env;
        let caches_changed = self.provider_model_caches != model_caches;

        if !providers_changed && !env_changed && !caches_changed {
            return;
        }

        self.providers = providers;
        self.global_env = global_env;
        self.provider_model_caches = model_caches;

        if providers_changed || caches_changed {
            self.providers_revision = self.providers_revision.wrapping_add(1);
            self.ensure_valid_default_provider();
            self.quota_store.update(cx, |store, cx| {
                store.on_providers_changed(None, true, cx);
            });
        }

        self.notify_changed(StateChange::SETTINGS, cx);
    }

    fn reconcile_chat_record(
        &mut self,
        chat_id: &ChatId,
        record: Option<ChatRecord>,
        cx: &mut Context<Self>,
    ) {
        let Some(record) = record else {
            self.reconcile_chat_deleted(chat_id, cx);
            return;
        };

        if record.lifecycle != ChatLifecycle::Open {
            self.reconcile_chat_deleted(chat_id, cx);
            return;
        }

        match record.chat_type {
            ChatType::Main => {
                let incoming = ChatSummary::from(record);

                if let Some(existing) = self.chats.iter_mut().find(|chat| &chat.chat_id == chat_id)
                {
                    let unchanged = existing.workspace_id == incoming.workspace_id
                        && existing.provider_id == incoming.provider_id
                        && existing.provider_type == incoming.provider_type
                        && existing.cwd == incoming.cwd
                        && existing.auto_title == incoming.auto_title
                        && existing.title == incoming.title
                        && existing.has_custom_title == incoming.has_custom_title
                        && existing.hibernated == incoming.hibernated
                        && existing.pinned == incoming.pinned
                        && existing.last_mode_id == incoming.last_mode_id
                        && existing.last_model_id == incoming.last_model_id
                        && existing.last_thought_level == incoming.last_thought_level
                        && existing.bot_id == incoming.bot_id
                        && existing.persisted;

                    if unchanged {
                        return;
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
                            (Some(a), None) | (None, Some(a)) => Some(a),
                            (None, None) => None,
                        };

                    existing.bot_id = incoming.bot_id;
                    existing.persisted = true;

                    self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);
                } else {
                    self.chats.push(incoming);
                    self.notify_changed(StateChange::CHATS_CATALOG.union(StateChange::FEED), cx);
                }
            }
            ChatType::Side => {
                let Some(parent_id) = record.parent_chat_id.clone() else {
                    return;
                };
                let Some(panel) = self.right_panels.get_mut(&parent_id) else {
                    return;
                };

                let entry = SideChatEntry::from_record(record, &parent_id);

                if let Some(existing) = panel
                    .side_chats
                    .iter_mut()
                    .find(|item| &item.chat_id == chat_id)
                {
                    let unchanged = existing.title == entry.title
                        && existing.custom_title == entry.custom_title
                        && existing.provider_id == entry.provider_id
                        && existing.provider_type == entry.provider_type
                        && existing.updated_at_ms == entry.updated_at_ms;

                    if unchanged {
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

        if let Some(idx) = self.chats.iter().position(|chat| &chat.chat_id == chat_id) {
            self.chats.remove(idx);
            self.nav_history.remove_chat(chat_id);
            self.background_views.remove(chat_id);
            self.drafts.remove(chat_id);
            self.right_panels.remove(chat_id);
            self.external_sync_statuses.remove(chat_id);
            release_chat_html_previews(chat_id, cx);

            if self.active_chat_id.as_ref() == Some(chat_id) {
                let replacement = self
                    .active_workspace_id
                    .as_ref()
                    .and_then(|ws_id| {
                        self.chats
                            .iter()
                            .find(|chat| &chat.workspace_id == ws_id)
                            .map(|chat| chat.chat_id.clone())
                    })
                    .or_else(|| self.chats.first().map(|chat| chat.chat_id.clone()));
                self.active_chat_id = replacement;
            }

            main_removed = true;
        }

        let mut side_removed = false;
        let side_tab = AuxTabId::SideChat(chat_id.clone());

        for panel in self.right_panels.values_mut() {
            let before = panel.side_chats.len();
            panel.side_chats.retain(|entry| &entry.chat_id != chat_id);
            let tab_removed = panel.remove_open_tab(&side_tab);

            if panel.side_chats.len() != before || tab_removed {
                side_removed = true;
            }
        }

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
