//! Desktop `HostEvent` subscription and idempotent state reconciliation.
//!
//! Subscribes `AppState` to `ChatRuntime::subscribe_host_events()` once the runtime is ready
//! so mutations initiated by mobile/web remote clients, bots, or automations stay in sync
//! with the desktop shell without duplicating redraws for desktop-originated writes.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::time::{Duration, Instant};

use gpui::Context;
use nmd_base::id::{ChatId, ProviderId};
use nmd_chat::host_events::{HostAttentionEvent, HostAttentionType, HostEvent};
use nmd_chat_core::format_assistant_reply_preview;
use nmd_i18n::tr;
use nmd_protocol::chat::TurnOutcome;
use nmd_protocol::provider::DiscoveredProviderModel;
use nmd_protocol::workspace::{ChatLifecycle, ChatType};
use nmd_storage::provider::{ProviderConfig, ProviderEnvVar};
use nmd_storage::records::{ChatRecord, WorkspaceConfig};
use tokio::sync::broadcast::error::RecvError;

use crate::app_state::models::{
    ActiveSurface, ChatSummary, chat_tab_order_key, display_chat_title, partition_pinned_first,
};
use crate::app_state::right_panel::{AuxTabId, SideChatEntry};
use crate::app_state::{AppState, ChatTeardown, DesktopUiStateUpdate, StateChange, UnreadClear};
#[cfg(not(test))]
use crate::notifications::submit_os_notification;
use crate::notifications::{
    DesktopAttentionTrigger, DesktopNotification, DesktopNotificationType,
    attention_trigger_from_host, evaluate_host_attention_notification,
};

const TURN_ATTENTION_DEDUP_WINDOW: Duration = Duration::from_secs(2);

fn format_desktop_notification(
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
            .filter(|label| !label.is_empty())
            .map_or(base_body.clone(), |label| {
                let prefix = format!("[{label}] ");

                if base_body.starts_with(&prefix) {
                    base_body.clone()
                } else {
                    format!("{prefix}{base_body}")
                }
            })
    } else {
        base_body
    };

    (title, body)
}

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
        let Some(mut rx) = self
            .runtime
            .chat_runtime()
            .map(|rt| rt.subscribe_host_events())
        else {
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
                            s.reload_chats_from_runtime(cx);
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

    pub(crate) fn handle_host_event(&mut self, event: HostEvent, cx: &mut Context<Self>) {
        match event {
            HostEvent::WorkspacesChanged => self.reload_workspaces_from_runtime(cx),
            HostEvent::ProvidersChanged => self.reload_providers_from_runtime(cx),
            HostEvent::ProviderStatus(snapshot) => self.apply_provider_status(*snapshot, cx),
            HostEvent::ChatSummaryChanged { chat_id } => {
                let target = chat_id.clone();
                let fut = self.runtime.call_runtime_flushed(cx, move |rt| async move {
                    rt.db().read(move |rx| rx.get_chat(&target)).await
                });
                Self::spawn_reconcile(fut, cx, move |s, rec, cx| {
                    s.reconcile_chat_record(&chat_id, rec, cx);
                });
            }
            HostEvent::ChatDeleted { chat_id } => self.reconcile_chat_deleted(&chat_id, cx),
            HostEvent::TurnSettled {
                chat_id,
                outcome,
                assistant_text,
                ..
            } => self.handle_host_turn_settled(chat_id, outcome, assistant_text, cx),
            HostEvent::Attention(event) => self.handle_host_attention_event(*event, cx),
            HostEvent::ProviderQuotas(_) => {}
        }
    }

    fn handle_host_attention_event(&mut self, event: HostAttentionEvent, cx: &mut Context<Self>) {
        match event.ty {
            HostAttentionType::TurnFinished => {
                self.pending.recent_turn_attention.insert(
                    event.chat_id.clone(),
                    (TurnOutcome::Completed, Instant::now()),
                );
            }
            HostAttentionType::TurnFailed => {
                self.pending
                    .recent_turn_attention
                    .insert(event.chat_id.clone(), (TurnOutcome::Error, Instant::now()));
            }
            HostAttentionType::ApprovalNeeded
            | HostAttentionType::QuestionAsked
            | HostAttentionType::ArtifactReviewNeeded => {}
        }

        let is_foreground = self.is_foreground_chat(&event.chat_id);
        let prefs = &self.cfg.prefs;

        let decision = evaluate_host_attention_notification(
            attention_trigger_from_host(event.ty),
            is_foreground,
            prefs.notify_on_turn_complete,
            prefs.notify_on_approval,
        );

        if decision.mark_unread {
            self.mark_chat_unread_from_host(&event.chat_id, cx);
        }

        let Some(ty) = decision.desktop_notification else {
            return;
        };

        let (raw_title, chat_preview, chat_blocker) = self
            .chat_ref(&event.chat_id)
            .map(|chat| {
                let title = if chat.title.trim().is_empty() {
                    event.chat_title.clone()
                } else {
                    chat.title.clone()
                };

                (
                    title,
                    chat.activity.latest_preview.clone(),
                    chat.activity.pending_blocker_title.clone(),
                )
            })
            .unwrap_or_else(|| (event.chat_title.clone(), None, None));

        let fallback_detail = match ty {
            DesktopNotificationType::TurnComplete => chat_preview.as_deref(),
            DesktopNotificationType::ApprovalNeeded => chat_blocker.as_deref(),
        };

        let raw_detail = (!event.body.trim().is_empty())
            .then_some(event.body.as_str())
            .or(fallback_detail);

        let detail = self
            .cfg
            .prefs
            .notify_show_output_preview
            .then_some(raw_detail)
            .flatten();

        let approval_subagent_label = self
            .pending
            .approval_subagent_labels
            .get(&event.chat_id)
            .map(String::as_str);

        let (title, body) =
            format_desktop_notification(ty, &raw_title, detail, approval_subagent_label, cx);

        self.dispatch_desktop_notification(
            DesktopNotification {
                ty,
                chat_id: Some(event.chat_id),
                title,
                body,
            },
            cx,
        );
    }

    fn handle_host_turn_settled(
        &mut self,
        chat_id: ChatId,
        outcome: TurnOutcome,
        assistant_text: String,
        cx: &mut Context<Self>,
    ) {
        if let Some((recent_outcome, recorded_at)) =
            self.pending.recent_turn_attention.remove(&chat_id)
            && recent_outcome == outcome
            && recorded_at.elapsed() <= TURN_ATTENTION_DEDUP_WINDOW
        {
            return;
        }

        let is_foreground = self.is_foreground_chat(&chat_id);
        let prefs = &self.cfg.prefs;

        let decision = evaluate_host_attention_notification(
            DesktopAttentionTrigger::TurnSettled(outcome),
            is_foreground,
            prefs.notify_on_turn_complete,
            prefs.notify_on_approval,
        );

        if decision.mark_unread {
            self.mark_chat_unread_from_host(&chat_id, cx);
        }

        let Some(ty) = decision.desktop_notification else {
            return;
        };

        let (raw_title, chat_preview) = self
            .chat_ref(&chat_id)
            .map(|chat| (chat.title.clone(), chat.activity.latest_preview.clone()))
            .unwrap_or_default();

        let extracted_preview = format_assistant_reply_preview(&assistant_text, 240);
        let raw_detail = extracted_preview.as_deref().or(chat_preview.as_deref());

        let detail = self
            .cfg
            .prefs
            .notify_show_output_preview
            .then_some(raw_detail)
            .flatten();

        let (title, body) = format_desktop_notification(ty, &raw_title, detail, None, cx);

        self.dispatch_desktop_notification(
            DesktopNotification {
                ty,
                chat_id: Some(chat_id),
                title,
                body,
            },
            cx,
        );
    }

    fn mark_chat_unread_from_host(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        if let Some(chat) = self.chat_mut(chat_id) {
            if !chat.activity.has_unread {
                chat.activity.has_unread = true;
                self.notify_changed(StateChange::FEED, cx);
            }
        } else if self.find_side_chat(chat_id).is_none() {
            self.pending.unread_chats.insert(chat_id.clone());
        }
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
        let seq = self.pending.providers_sync_seq.advance();
        let fut = self.runtime.load_providers_snapshot(cx);

        Self::spawn_reconcile(fut, cx, move |s, snap, cx| {
            if !s.pending.providers_sync_seq.is_current(seq) {
                return;
            }
            s.reconcile_providers_snapshot(snap.providers, snap.global_env, snap.model_caches, cx);
        });
    }

    pub(crate) fn reload_chats_from_runtime(&mut self, cx: &mut Context<Self>) {
        let seq = self.pending.chats_sync_seq.advance();
        let fut = self.runtime.load_open_main_chats_snapshot(cx);

        Self::spawn_reconcile(fut, cx, move |s, records, cx| {
            if !s.pending.chats_sync_seq.is_current(seq) {
                return;
            }
            s.reconcile_chats_snapshot(records, cx);
        });
    }

    fn reconcile_chats_snapshot(&mut self, records: Vec<ChatRecord>, cx: &mut Context<Self>) {
        let mut changed = false;
        let mut sidebar_layout_changed = false;
        let mut missing_workspace = false;
        let mut seen_ids = HashSet::with_capacity(records.len());

        for record in records {
            if record.lifecycle != ChatLifecycle::Open || record.chat_type != ChatType::Main {
                continue;
            }

            let chat_id = record.chat_id.clone();
            seen_ids.insert(chat_id.clone());
            let mut incoming = ChatSummary::from(record);
            let pending_unread = self.pending.unread_chats.remove(&chat_id);

            if let Some(existing) = self.chat_mut(&chat_id) {
                if merge_main_chat(existing, incoming) {
                    changed = true;
                }

                if pending_unread && !existing.activity.has_unread {
                    existing.activity.has_unread = true;
                    changed = true;
                }
            } else {
                if pending_unread {
                    incoming.activity.has_unread = true;
                }

                let workspace_id = incoming.workspace_id.clone();
                let tab_key = chat_tab_order_key(&incoming.chat_id);
                let prev_collapsed_len = self.layout.collapsed_ws.len();
                self.chats.push(incoming);
                self.uncollapse_workspace(&workspace_id);

                if self.workspaces.iter().any(|ws| ws.id == workspace_id) {
                    self.append_workspace_tab_key(&workspace_id, tab_key);
                    sidebar_layout_changed = true;
                } else if !self
                    .bot_home_workspaces
                    .iter()
                    .any(|ws| ws.id == workspace_id)
                {
                    missing_workspace = true;
                }

                if self.layout.collapsed_ws.len() != prev_collapsed_len {
                    sidebar_layout_changed = true;
                }

                changed = true;
            }
        }

        let removed_ids: Vec<ChatId> = self
            .chats
            .iter()
            .filter(|chat| chat.persisted && !seen_ids.contains(&chat.chat_id))
            .map(|chat| chat.chat_id.clone())
            .collect();

        for chat_id in removed_ids {
            self.reconcile_chat_deleted(&chat_id, cx);
            sidebar_layout_changed = true;
        }

        if sidebar_layout_changed {
            self.persist_desktop_ui(DesktopUiStateUpdate {
                collapsed_workspace_ids: Some(self.layout.collapsed_ws.clone()),
                workspace_tab_order: Some(self.layout.tab_order.clone()),
                ..DesktopUiStateUpdate::default()
            });
        }

        if missing_workspace {
            self.reload_workspaces_from_runtime(cx);
        }

        self.notify_if(
            changed,
            StateChange::CHATS_CATALOG.union(StateChange::FEED),
            cx,
        );
    }

    fn reconcile_workspaces_snapshot(
        &mut self,
        mut workspaces: Vec<WorkspaceConfig>,
        bot_home_workspaces: Vec<WorkspaceConfig>,
        removed_workspaces: Vec<WorkspaceConfig>,
        cx: &mut Context<Self>,
    ) {
        partition_pinned_first(&mut workspaces, |ws| ws.pinned);

        let bot_home_workspaces = if self.cfg.prefs.bots_enabled {
            bot_home_workspaces
        } else {
            Vec::new()
        };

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
        let Some(record) = record else {
            // Missing rows on `ChatSummaryChanged` occur for unpersisted local chats
            // (such as renaming right after `/new`); real deletions arrive via
            // `HostEvent::ChatDeleted`.
            return;
        };

        if record.lifecycle != ChatLifecycle::Open {
            self.reconcile_chat_deleted(chat_id, cx);
            return;
        }

        match record.chat_type {
            ChatType::Main => {
                let mut incoming = ChatSummary::from(record);
                let pending_unread = self.pending.unread_chats.remove(chat_id);

                let changed = if let Some(existing) = self.chat_mut(chat_id) {
                    let mut updated = merge_main_chat(existing, incoming);

                    if pending_unread && !existing.activity.has_unread {
                        existing.activity.has_unread = true;
                        updated = true;
                    }

                    updated
                } else {
                    if pending_unread {
                        incoming.activity.has_unread = true;
                    }

                    let workspace_id = incoming.workspace_id.clone();
                    let tab_key = chat_tab_order_key(&incoming.chat_id);
                    let prev_collapsed_len = self.layout.collapsed_ws.len();
                    self.chats.push(incoming);
                    self.uncollapse_workspace(&workspace_id);

                    let mut persist_sidebar = self.layout.collapsed_ws.len() != prev_collapsed_len;

                    if self.workspaces.iter().any(|ws| ws.id == workspace_id) {
                        self.append_workspace_tab_key(&workspace_id, tab_key);
                        persist_sidebar = true;
                    } else if !self
                        .bot_home_workspaces
                        .iter()
                        .any(|ws| ws.id == workspace_id)
                    {
                        self.reload_workspaces_from_runtime(cx);
                    }

                    if persist_sidebar {
                        self.persist_desktop_ui(DesktopUiStateUpdate {
                            collapsed_workspace_ids: Some(self.layout.collapsed_ws.clone()),
                            workspace_tab_order: Some(self.layout.tab_order.clone()),
                            ..DesktopUiStateUpdate::default()
                        });
                    }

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
        self.pending.unread_chats.remove(chat_id);
        self.pending.recent_turn_attention.remove(chat_id);
        self.pending.approval_subagent_labels.remove(chat_id);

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
