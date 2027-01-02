//! Native remote-chat hosting inside [`WorkspaceView`].
//!
//! Reuses the exact same `ChatView`, `MinimapView`, `ComposerView`, `StatusBar`,
//! `RunningItemsTrayView`, and `InsetCanvas` pipeline used by local chats, routing live
//! streaming, prompt submission, cancellation, permissions/questions, queue controls, and
//! history pagination to the paired remote computer via [`DesktopRemoteClientManager`].

use gpui::{
    AnyElement, App, Context, FontWeight, IntoElement, ParentElement, SharedString, Styled,
    WeakEntity, Window, div, px,
};
use gpui_tokio::Tokio;
use nmd_base::id::{
    BackgroundTaskId, ChatId, DeviceId, ProviderId, SubagentId, TranscriptItemId, WorkspaceId,
};
use nmd_chat_ui::{ChatView, LoadedItemDetail, release_owner_media_pins};
use nmd_protocol::chat::{
    BlobRef, FileReference, PermissionDecision, QuestionDecision, UrlDecision, ViewSlots,
};
use nmd_protocol::workspace::{WorkspaceGitBranch, WorkspaceType};
use nmd_remote_core::protocol::{
    ArtifactReviewAction, PromptSubmitIntent, RemoteCommand, UrlElicitationAction,
};
use nmd_storage::records::WorkspaceConfig;
use nmd_ui::{
    ActiveTheme, Badge, Button, EmptyState, Icon, IconName, StyledExt, UiSize, h_between_gap,
    h_stack, text_el, trunc_text, v_stack,
};

use crate::app_runtime::DesktopRemoteClientManager;
use crate::app_state::{ActiveSurface, HostTarget};
use crate::views::app_actions::{PromptPayload, push_optimistic_user_message};
use crate::views::chat_stream::{
    ChatStreamAttachment, StreamAttachmentEvent, spawn_chat_view,
    spawn_load_older_remote_history_page,
};
use crate::views::composer_view::{ComposerEvent, ComposerSessionState};
use crate::views::shell_overlays::OverlayToastExt;
use crate::views::view_helpers::{remote_peer_connection_badge, spawn_remote_command_with_toast};
use crate::views::workspace_view::chat_session_host::{
    PromptResponsePayload, clear_panel_prompt_submitting, rollback_optimistic_message,
};
use crate::views::workspace_view::{CachedChatEntry, WorkspaceView};

impl WorkspaceView {
    pub(super) fn is_remote_mode(&self) -> bool {
        self.active_remote_host.is_some()
    }

    pub(super) fn active_remote_chat_key(&self) -> Option<(DeviceId, ChatId)> {
        self.active_remote_chat.clone()
    }

    pub(super) fn handle_remote_peers_update(&mut self, cx: &mut Context<Self>) {
        let (rev, target_host, selected_chat, selected_bot, bot_panel_open, bot_panel_maximized) = {
            let rp = self.remote_peers.read(cx);

            let target_host = match rp.active_target() {
                HostTarget::Remote(id) => Some(id.clone()),
                HostTarget::Local => None,
            };

            (
                rp.revision(),
                target_host,
                rp.selected_remote_chat().cloned(),
                rp.selected_remote_bot().cloned(),
                rp.remote_bot_panel_open(),
                rp.remote_bot_panel_maximized(),
            )
        };

        if rev == self.revs.remote_peers {
            return;
        }

        self.revs.remote_peers = rev;

        let was_remote = self.active_remote_host.is_some();
        let host_changed = self.active_remote_host != target_host;
        self.active_remote_host = target_host.clone();

        // Staying completely local: zero workspace mutations or redraws.
        if !was_remote && target_host.is_none() {
            return;
        }

        // Returning from remote back to local workspace.
        if target_host.is_none() {
            self.active_remote_chat = None;
            self.active_remote_bot = None;
            self.remote_bot_panel_open = false;
            self.remote_bot_panel_maximized = false;
            self.active_remote_peer_online = false;
            self.active_remote_branch = None;
            self.active_remote_empty_summary = None;
            self.right_sidebar
                .update(cx, |p, cx| p.set_remote_bot(None, false, false, cx));
            self.sync_active_chat(true, cx);
            self.sync_active_terminals(cx);
            cx.notify();

            return;
        }

        let Some(host_id) = target_host else {
            return;
        };

        self.prune_remote_cached_views(cx);

        let next_remote_chat = selected_chat.filter(|(h, _)| h == &host_id);
        let next_remote_bot = selected_bot.filter(|(h, _)| h == &host_id);
        let next_bot_open = next_remote_bot.is_some() && bot_panel_open;
        let next_bot_max = next_bot_open && bot_panel_maximized;
        let switched_chat = self.active_remote_chat != next_remote_chat;

        let bot_panel_changed = self.active_remote_bot != next_remote_bot
            || self.remote_bot_panel_open != next_bot_open
            || self.remote_bot_panel_maximized != next_bot_max;

        let open_toggled = self.remote_bot_panel_open != next_bot_open;
        self.active_remote_bot = next_remote_bot.clone();
        self.remote_bot_panel_open = next_bot_open;
        self.remote_bot_panel_maximized = next_bot_max;

        // Local-only terminal drawer stays closed on remote targets; right sidebar switches to
        // remote Bot panel mode when a remote Bot chat is selected.
        if !was_remote {
            self.terminal_drawer_open = false;
            self.animate_terminal_drawer = false;
            self.right_panel.open = false;
            self.right_panel.maximized = false;
            self.right_panel.animate = false;
            self.right_sidebar
                .update(cx, |p, cx| p.set_parent_chat(None, cx));
        }

        if bot_panel_changed || !was_remote {
            self.right_panel.animate = was_remote && open_toggled && !switched_chat;
            self.right_sidebar.update(cx, |p, cx| {
                p.set_remote_bot(next_remote_bot, next_bot_open, next_bot_max, cx);
            });
        }

        let Some((host_id, chat_id)) = next_remote_chat else {
            let next_empty_summary = self.remote_peers.read(cx).peer(&host_id).map(|peer| {
                let can_create = peer.connection_state.is_online()
                    && !peer.workspaces.is_empty()
                    && !peer.providers.is_empty();

                (
                    peer.host_name.clone(),
                    peer.connection_state.clone(),
                    can_create,
                )
            });

            let surface_changed = self.active_remote_chat.is_some()
                || host_changed
                || !was_remote
                || self.active_remote_empty_summary != next_empty_summary;

            if self.active_remote_chat.is_some() || host_changed || !was_remote {
                self.active_remote_chat = None;
                self.active_remote_peer_online = false;
                self.active_remote_branch = None;
                self.clear_active_chat_surface(true, cx);
            }

            self.active_remote_empty_summary = next_empty_summary;

            if surface_changed {
                cx.notify();
            }

            return;
        };

        self.active_remote_empty_summary = None;

        if switched_chat && let Some(prev_pane) = self.active_chat_pane() {
            release_owner_media_pins(prev_pane.entity_id(), cx);
        }

        let key = (host_id.clone(), chat_id.clone());

        let (peer_online, peer_epoch) = self
            .remote_peers
            .read(cx)
            .peer(&host_id)
            .map(|p| (p.connection_state.is_online(), p.connection_epoch))
            .unwrap_or((false, 0));

        let mut reattached = false;

        let should_attach = match self.remote_cached_views.get(&key) {
            None => true,
            Some(entry) => {
                peer_online
                    && !entry.stream.is_live()
                    && !entry.stream.is_attaching()
                    && self.remote_attached_epochs.get(&key).copied() != Some(peer_epoch)
            }
        };

        if should_attach {
            self.attach_remote_chat_entry(&host_id, &chat_id, peer_epoch, cx);
            reattached = true;
        }

        self.active_remote_chat = Some(key.clone());
        self.active_chat_id = Some(chat_id.clone());

        let remote_branch = self.remote_git_branch_for_chat(&host_id, &chat_id, cx);
        let needs_full_bind = switched_chat || host_changed || !was_remote || reattached;
        let online_changed = self.active_remote_peer_online != peer_online;
        let branch_changed = self.active_remote_branch != remote_branch;

        self.active_remote_peer_online = peer_online;
        self.active_remote_branch = remote_branch.clone();

        if !needs_full_bind && !online_changed && !branch_changed {
            if bot_panel_changed {
                cx.notify();
            }

            return;
        }

        let (chat_width, auto_load) = (
            self.last_slice.chat_width,
            self.last_slice.auto_load_external_images,
        );

        if let Some(pane) = self.remote_cached_views.get(&key).map(|e| e.pane.clone()) {
            if needs_full_bind {
                pane.update(cx, |p, cx| {
                    p.set_chat_width(chat_width, cx);
                    p.set_auto_load_external_images(auto_load, cx);
                });

                let (slots, metrics, minimap_state, plan_docked, subagents_docked) = {
                    let p = pane.read(cx);

                    (
                        p.slots().clone(),
                        p.latest_metrics().cloned(),
                        p.minimap_sync_state(),
                        p.is_plan_docked(),
                        p.is_subagents_docked(),
                    )
                };

                self.minimap
                    .update(cx, |m, cx| m.sync_state(minimap_state, cx));
                self.chat_host.bind_chat(&pane, cx);
                self.sync_running_items_tray(&chat_id, &slots, subagents_docked, chat_width, cx);
                self.sync_remote_composer_from_slots(&host_id, &chat_id, &slots, plan_docked, cx);

                self.status_bar.update(cx, |bar, cx| {
                    bar.set_has_workspace(true, cx);
                    bar.set_git_branch(remote_branch, cx);
                    bar.set_phase(slots.phase, cx);
                    bar.set_metrics(metrics, cx);
                });

                if (switched_chat || !was_remote)
                    && self.last_slice.active_surface == ActiveSurface::Workspace
                {
                    self.schedule_focus_composer_on_interaction(cx);
                }

                cx.notify();
            } else {
                if online_changed {
                    let (slots, plan_docked) = {
                        let p = pane.read(cx);
                        (p.slots().clone(), p.is_plan_docked())
                    };

                    self.sync_remote_composer_from_slots(
                        &host_id,
                        &chat_id,
                        &slots,
                        plan_docked,
                        cx,
                    );

                    cx.notify();
                }

                if branch_changed {
                    self.status_bar.update(cx, |bar, cx| {
                        bar.set_git_branch(remote_branch, cx);
                    });
                }
            }
        }
    }

    fn prune_remote_cached_views(&mut self, cx: &App) {
        let rp = self.remote_peers.read(cx);
        let snap = rp.snapshot();

        self.remote_cached_views.retain(|(host_id, chat_id), _| {
            snap.peers
                .iter()
                .find(|p| &p.host_id == host_id)
                .is_some_and(|p| p.chats.iter().any(|c| &c.chat_id == chat_id))
        });

        self.remote_attached_epochs
            .retain(|key, _| self.remote_cached_views.contains_key(key));
        self.remote_composer_meta_cache
            .retain(|key, _| self.remote_cached_views.contains_key(key));
        self.remote_composer_meta_in_flight
            .retain(|key| self.remote_cached_views.contains_key(key));
        self.remote_attach_errors
            .retain(|key, _| self.remote_cached_views.contains_key(key));
    }

    fn remote_git_branch_for_chat(
        &self,
        host_id: &DeviceId,
        chat_id: &ChatId,
        cx: &App,
    ) -> Option<WorkspaceGitBranch> {
        let rp = self.remote_peers.read(cx);
        let peer = rp.peer(host_id)?;
        let chat = peer.chats.iter().find(|c| &c.chat_id == chat_id)?;
        let ws = peer.workspaces.iter().find(|w| w.id == chat.workspace_id)?;
        let branch = ws.git_branch.as_deref()?.trim();

        if branch.is_empty() {
            return None;
        }

        Some(WorkspaceGitBranch {
            cwd: ws.root_path.clone(),
            branch: Some(branch.to_string()),
            detached: false,
            commit_short: None,
            commit_full: None,
        })
    }

    fn attach_remote_chat_entry(
        &mut self,
        host_id: &DeviceId,
        chat_id: &ChatId,
        peer_epoch: u64,
        cx: &mut Context<Self>,
    ) {
        let key = (host_id.clone(), chat_id.clone());
        let chat_width = self.last_slice.chat_width;
        self.remote_attached_epochs.insert(key.clone(), peer_epoch);
        self.remote_attach_errors.remove(&key);

        let (workspace_name, workspace_root) = {
            let rp = self.remote_peers.read(cx);

            let info = rp.peer(host_id).and_then(|peer| {
                let chat = peer.chats.iter().find(|c| &c.chat_id == chat_id)?;
                let ws = peer.workspaces.iter().find(|w| w.id == chat.workspace_id)?;
                Some((
                    ws.name.clone(),
                    Some(SharedString::from(ws.root_path.clone())),
                ))
            });

            info.unwrap_or_else(|| ("Remote Workspace".to_string(), None))
        };

        let mut view_config = self.window_runtime.chat_view_config(
            workspace_root,
            self.window_handle,
            self.last_slice.auto_load_external_images,
        );
        view_config.side_chat_action_enabled = false;

        let (pane, pane_sub) = if let Some(existing) = self.remote_cached_views.remove(&key) {
            existing.pane.update(cx, |p, cx| {
                view_config.apply(p, cx);
            });
            (existing.pane, existing._pane_sub)
        } else {
            let pane = spawn_chat_view(
                chat_id.clone(),
                workspace_name,
                chat_width,
                &view_config,
                cx,
            );
            let sub = cx.subscribe(&pane, |this, _, ev, cx| this.handle_chat_view_event(ev, cx));
            (pane, sub)
        };

        let stream = if let Some(manager) = self.store.read(cx).runtime().remote_peers() {
            let pane_weak = pane.downgrade();
            let outline_manager = manager.clone();
            let outline_host = host_id.clone();
            let outline_chat = chat_id.clone();

            let err_key = key.clone();

            ChatStreamAttachment::attach_remote(
                host_id.clone(),
                chat_id.clone(),
                &pane,
                manager,
                move |this, event, cx| match event {
                    StreamAttachmentEvent::Attached(meta) => {
                        let had_err = this.remote_attach_errors.remove(&err_key).is_some();

                        if meta.has_unloaded_history {
                            this.spawn_remote_outline_load(
                                outline_manager.clone(),
                                outline_host.clone(),
                                outline_chat.clone(),
                                pane_weak.clone(),
                                cx,
                            );
                        }

                        if this.active_remote_chat.as_ref()
                            == Some(&(outline_host.clone(), outline_chat.clone()))
                        {
                            this.handle_remote_slots_changed(
                                &outline_host,
                                &outline_chat,
                                true,
                                true,
                                cx,
                            );

                            if had_err {
                                cx.notify();
                            }
                        }
                    }
                    StreamAttachmentEvent::AttachError(err) => {
                        this.remote_attach_errors
                            .insert(err_key.clone(), err.to_string());

                        if this.active_remote_chat.as_ref() == Some(&err_key) {
                            cx.notify();
                        }
                    }
                    StreamAttachmentEvent::Updated => {}
                },
                cx,
            )
        } else {
            ChatStreamAttachment::detached()
        };

        self.remote_cached_views.insert(
            key,
            CachedChatEntry {
                pane,
                _pane_sub: pane_sub,
                stream,
            },
        );
    }

    fn spawn_remote_outline_load(
        &self,
        manager: DesktopRemoteClientManager,
        host_id: DeviceId,
        chat_id: ChatId,
        pane_weak: WeakEntity<ChatView>,
        cx: &mut Context<Self>,
    ) {
        let task = Tokio::spawn(cx, async move { manager.outline(host_id, chat_id).await });

        cx.spawn(async move |_, cx| {
            if let Ok(Ok(outline)) = task.await {
                let _ = pane_weak.update(cx, |p, cx| p.set_outline_entries(outline.entries, cx));
            }
        })
        .detach();
    }

    pub(super) fn sync_remote_composer_from_slots(
        &mut self,
        host_id: &DeviceId,
        chat_id: &ChatId,
        slots: &ViewSlots,
        plan_docked: bool,
        cx: &mut Context<Self>,
    ) {
        let (workspace, provider_id, provider_type, peer_online) = {
            let rp = self.remote_peers.read(cx);

            if let Some(peer) = rp.peer(host_id) {
                let chat = peer.chats.iter().find(|c| &c.chat_id == chat_id);
                let active_bot = rp
                    .selected_remote_bot()
                    .filter(|(h, _)| h == host_id)
                    .and_then(|(_, bid)| peer.bots.iter().find(|b| &b.bot_id == bid));

                let ws_id = chat
                    .map(|c| &c.workspace_id)
                    .or_else(|| active_bot.map(|b| &b.workspace_id));

                let ws = ws_id.and_then(|target_ws_id| {
                    peer.workspaces
                        .iter()
                        .find(|w| &w.id == target_ws_id)
                        .map(|w| WorkspaceConfig {
                            id: w.id.clone(),
                            name: w.name.clone(),
                            root_path: w.root_path.clone(),
                            additional_dirs: Vec::new(),
                            trust_policy: None,
                            default_provider_id: None,
                            workspace_type: if active_bot.is_some() {
                                WorkspaceType::BotHome
                            } else {
                                WorkspaceType::Standard
                            },
                            bot_id: active_bot.map(|b| b.bot_id.clone()),
                            temporary: w.temporary,
                            pinned: false,
                            created_at_ms: 0,
                            updated_at_ms: 0,
                        })
                });

                let provider_id = chat
                    .map(|c| c.provider_id.clone())
                    .or_else(|| active_bot.map(|b| b.provider_id.clone()));

                let provider_type = provider_id.as_ref().and_then(|pid| {
                    peer.providers
                        .iter()
                        .find(|p| &p.id == pid)
                        .map(|p| p.provider_type)
                });

                (
                    ws,
                    provider_id,
                    provider_type,
                    peer.connection_state.is_online(),
                )
            } else {
                (None, None, None, false)
            }
        };

        let key = (host_id.clone(), chat_id.clone());

        let (config_options, commands) = if slots.composer_meta_omitted {
            if let Some((cached_hash, cached)) = self.remote_composer_meta_cache.get(&key)
                && *cached_hash == slots.composer_meta_hash
            {
                (cached.config_options.clone(), cached.commands.clone())
            } else {
                if peer_online && self.remote_composer_meta_in_flight.insert(key.clone()) {
                    self.spawn_remote_composer_meta_fetch(host_id.clone(), chat_id.clone(), cx);
                }
                (slots.config_options.clone(), slots.commands.clone())
            }
        } else {
            (slots.config_options.clone(), slots.commands.clone())
        };

        let session = ComposerSessionState {
            chat_id: Some(chat_id.clone()),
            workspace,
            provider_id,
            provider_type,
            is_live: peer_online,
            phase: slots.phase,
            config_options,
            commands,
            supports_images: None,
            usage: slots.usage,
            context_composition: slots.context_composition.clone(),
            session_stats: slots.session_stats,
            queued_prompts: slots.queued_prompts.clone().unwrap_or_default(),
            queue_paused_reason: slots.queue_paused_reason,
            pending_permissions: slots.pending_permissions.clone(),
            pending_questions: slots.pending_questions.clone().unwrap_or_default(),
            pending_url_elicitations: slots.pending_url_elicitations.clone().unwrap_or_default(),
            plan: slots.plan.clone(),
            plan_docked,
            last_error: slots.last_error.clone(),
            last_model_activity_at_ms: slots.last_model_activity_at_ms,
            auth_reconnecting: false,
            has_auth_retry_prompt: false,
            models_refreshing: false,
        };

        self.composer
            .update(cx, |composer, cx| composer.sync_session(session, cx));
    }

    fn spawn_remote_composer_meta_fetch(
        &mut self,
        host_id: DeviceId,
        chat_id: ChatId,
        cx: &mut Context<Self>,
    ) {
        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            self.remote_composer_meta_in_flight
                .remove(&(host_id, chat_id));
            return;
        };

        let req_host = host_id.clone();
        let req_chat = chat_id.clone();
        let task = Tokio::spawn(cx, async move {
            manager.get_chat_composer_meta(req_host, req_chat).await
        });

        cx.spawn(async move |this, cx| {
            let res = task.await;

            let _ = this.update(cx, |this, cx| {
                let key = (host_id.clone(), chat_id.clone());
                this.remote_composer_meta_in_flight.remove(&key);

                let Ok(Ok(meta)) = res else {
                    return;
                };

                let hash =
                    (!meta.composer_meta_hash.is_empty()).then(|| meta.composer_meta_hash.clone());

                this.remote_composer_meta_cache
                    .insert(key.clone(), (hash.clone(), meta.clone()));

                if let Some(entry) = this.remote_cached_views.get(&key) {
                    let pane = entry.pane.clone();

                    pane.update(cx, |p, _cx| {
                        p.apply_composer_meta(
                            meta.config_options.clone(),
                            meta.commands.clone(),
                            hash,
                        );
                    });

                    if this.active_remote_chat.as_ref() == Some(&key) {
                        let (slots, plan_docked) = {
                            let p = pane.read(cx);
                            (p.slots().clone(), p.is_plan_docked())
                        };

                        this.sync_remote_composer_from_slots(
                            &host_id,
                            &chat_id,
                            &slots,
                            plan_docked,
                            cx,
                        );
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn handle_remote_slots_changed(
        &mut self,
        host_id: &DeviceId,
        chat_id: &ChatId,
        phase_changed: bool,
        composer_slots_changed: bool,
        cx: &mut Context<Self>,
    ) {
        let key = (host_id.clone(), chat_id.clone());

        if self.active_remote_chat.as_ref() != Some(&key) {
            return;
        }

        let Some(pane) = self.remote_cached_views.get(&key).map(|e| e.pane.clone()) else {
            return;
        };

        let (slots, metrics, plan_docked, subagents_docked) = {
            let p = pane.read(cx);

            (
                p.slots().clone(),
                p.latest_metrics().cloned(),
                p.is_plan_docked(),
                p.is_subagents_docked(),
            )
        };

        if composer_slots_changed {
            self.sync_remote_composer_from_slots(host_id, chat_id, &slots, plan_docked, cx);
        }

        if phase_changed || composer_slots_changed {
            self.sync_running_items_tray(
                chat_id,
                &slots,
                subagents_docked,
                self.last_slice.chat_width,
                cx,
            );

            self.status_bar.update(cx, |bar, cx| {
                bar.set_phase(slots.phase, cx);
                bar.set_metrics(metrics, cx);
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn submit_remote_prompt(
        &mut self,
        host_id: DeviceId,
        chat_id: ChatId,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        steer: bool,
        clear_draft_window: Option<&Window>,
        cx: &mut Context<Self>,
    ) {
        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        if let Some(window) = clear_draft_window {
            self.composer.update(cx, |c, cx| c.clear_draft(window, cx));
        }

        let key = (host_id.clone(), chat_id.clone());

        let optimistic = self.remote_cached_views.get(&key).map(|entry| {
            let payload = PromptPayload {
                text: text.clone(),
                attachments: attachments.clone(),
                references: references.clone(),
                steer,
            };

            push_optimistic_user_message(&entry.pane, &payload, None, cx)
        });

        let intent = if steer {
            PromptSubmitIntent::Steer
        } else {
            PromptSubmitIntent::Auto
        };

        let task = Tokio::spawn(cx, async move {
            manager
                .request(
                    host_id,
                    RemoteCommand::PromptSubmit {
                        chat_id,
                        text,
                        attachments,
                        references,
                        intent,
                    },
                )
                .await
        });

        cx.spawn(async move |this, cx| {
            let res = task.await;

            let err_msg = match res {
                Ok(Ok(_)) => None,
                Ok(Err(err)) => Some(err.to_string()),
                Err(err) => Some(err.to_string()),
            };

            if let Some(err) = err_msg {
                let _ = this.update(cx, |this, cx| {
                    rollback_optimistic_message(optimistic.as_ref(), cx);
                    this.overlays.toast_err(err, None, cx);
                });
            }
        })
        .detach();
    }

    pub(super) fn run_remote_chat_command(
        &self,
        host_id: DeviceId,
        command: RemoteCommand,
        cx: &mut Context<Self>,
    ) {
        spawn_remote_command_with_toast(&self.store, &self.overlays, host_id, command, cx);
    }

    pub(super) fn load_remote_chat_item_details(
        &mut self,
        host_id: DeviceId,
        chat_id: ChatId,
        subagent_id: Option<SubagentId>,
        item_ids: Vec<TranscriptItemId>,
        cx: &mut Context<Self>,
    ) {
        if item_ids.is_empty() {
            return;
        }

        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        let target_pane: Option<WeakEntity<ChatView>> = if subagent_id.is_some() {
            self.active_subagent_sheet()
                .filter(|(sheet_chat_id, _, _)| sheet_chat_id == &chat_id)
                .map(|(_, sheet, _)| sheet.read(cx).chat_view().downgrade())
        } else {
            self.remote_cached_views
                .get(&(host_id.clone(), chat_id.clone()))
                .map(|entry| entry.pane.downgrade())
        };

        let Some(pane_weak) = target_pane else {
            return;
        };

        let req_ids = item_ids.clone();

        let task = Tokio::spawn(cx, async move {
            if let Some(sub_id) = subagent_id {
                manager
                    .get_subagent_item_details(host_id, chat_id, sub_id, item_ids, Vec::new())
                    .await
            } else {
                manager
                    .get_chat_item_details(host_id, chat_id, item_ids, Vec::new())
                    .await
            }
        });

        cx.spawn(async move |_this, cx| {
            let details: Vec<LoadedItemDetail> = match task.await {
                Ok(Ok(list)) => list
                    .into_iter()
                    .map(|detail| LoadedItemDetail {
                        item_id: detail.item_id,
                        input_text: detail.input_text,
                        output_text: detail.output_text,
                        diffs: detail.diffs,
                        thought_text: detail.thought_text,
                        text: detail.text,
                    })
                    .collect(),
                _ => Vec::new(),
            };

            let _ = pane_weak.update(cx, |pane, cx| {
                pane.apply_loaded_item_details(&req_ids, details, cx);
            });
        })
        .detach();
    }

    pub(super) fn dispatch_remote_prompt_response(
        &mut self,
        host_id: DeviceId,
        chat_id: ChatId,
        request_id: &str,
        payload: PromptResponsePayload,
        cx: &mut Context<Self>,
    ) {
        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        let kind = payload.kind();
        let req_id_owned = request_id.to_string();

        let command = match payload {
            PromptResponsePayload::Permission(decision) => {
                let option_id = match decision {
                    PermissionDecision::Selected { option_id } => Some(option_id),
                    PermissionDecision::Cancelled => None,
                };

                RemoteCommand::PermissionRespond {
                    chat_id,
                    request_id: req_id_owned.clone(),
                    option_id,
                }
            }
            PromptResponsePayload::Question(decision) => {
                let answers = match decision {
                    QuestionDecision::Accepted { answers } => Some(answers),
                    QuestionDecision::Declined | QuestionDecision::Cancelled => None,
                };

                RemoteCommand::QuestionRespond {
                    chat_id,
                    request_id: req_id_owned.clone(),
                    answers,
                }
            }
            PromptResponsePayload::Url(decision) => {
                let action = match decision {
                    UrlDecision::Accepted => UrlElicitationAction::Accept,
                    UrlDecision::Declined => UrlElicitationAction::Decline,
                    UrlDecision::Cancelled => UrlElicitationAction::Cancel,
                };

                RemoteCommand::UrlElicitationRespond {
                    chat_id,
                    request_id: req_id_owned.clone(),
                    action,
                }
            }
        };

        let panel = self.composer.read(cx).prompt_cards().clone();
        let task = Tokio::spawn(cx, async move { manager.request(host_id, command).await });

        cx.spawn(async move |this, cx| {
            let err_msg = match task.await {
                Ok(Ok(_)) => None,
                Ok(Err(err)) => Some(err.to_string()),
                Err(err) => Some(err.to_string()),
            };

            if let Some(err) = err_msg {
                let _ = this.update(cx, |this, cx| {
                    clear_panel_prompt_submitting(kind, &panel, &req_id_owned, cx);
                    this.overlays.toast_err(err, None, cx);
                });
            }
        })
        .detach();
    }

    pub(super) fn dispatch_remote_composer_event(
        &mut self,
        host_id: DeviceId,
        chat_id: ChatId,
        event: &ComposerEvent,
        cx: &mut Context<Self>,
    ) {
        let cmd = match event {
            ComposerEvent::CancelTurn => Some(RemoteCommand::TurnCancel { chat_id }),
            ComposerEvent::SetConfigOption { config_id, value } => Some(RemoteCommand::ConfigSet {
                chat_id,
                config_id: config_id.clone(),
                value: value.clone(),
            }),
            ComposerEvent::SetMode(mode_id) => Some(RemoteCommand::ModeSet {
                chat_id,
                mode_id: mode_id.clone(),
            }),
            ComposerEvent::RemoveQueuedPrompt(item_id) => Some(RemoteCommand::QueueRemove {
                chat_id,
                item_id: item_id.clone(),
            }),
            ComposerEvent::PauseQueue => Some(RemoteCommand::QueuePause { chat_id }),
            ComposerEvent::ResumeQueue => Some(RemoteCommand::QueueResume { chat_id }),
            ComposerEvent::ClearQueue => Some(RemoteCommand::QueueClear { chat_id }),
            ComposerEvent::SteerQueuedPrompt(item_id) => Some(RemoteCommand::QueueSteer {
                chat_id,
                item_id: item_id.clone(),
            }),
            ComposerEvent::UpdateQueuedPrompt { item_id, text, .. } => {
                Some(RemoteCommand::QueueUpdate {
                    chat_id,
                    item_id: item_id.clone(),
                    text: text.clone(),
                })
            }
            ComposerEvent::SetQueuedPromptEditing {
                item_id, editing, ..
            } => Some(RemoteCommand::QueueSetEditing {
                chat_id,
                item_id: (*editing).then(|| item_id.clone()),
            }),
            _ => None,
        };

        if let Some(cmd) = cmd {
            self.run_remote_chat_command(host_id, cmd, cx);
        }
    }

    pub(super) fn load_older_remote_history(
        &self,
        host_id: DeviceId,
        chat_id: ChatId,
        before_index: usize,
        request_epoch: u64,
        cx: &mut Context<Self>,
    ) {
        let key = (host_id.clone(), chat_id.clone());

        let Some(pane_weak) = self
            .remote_cached_views
            .get(&key)
            .map(|e| e.pane.downgrade())
        else {
            return;
        };

        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        spawn_load_older_remote_history_page(
            manager,
            host_id,
            pane_weak,
            chat_id,
            before_index,
            request_epoch,
            cx,
        );
    }

    pub(super) fn proceed_remote_artifact(
        &self,
        host_id: DeviceId,
        chat_id: ChatId,
        artifact_id: String,
        cx: &mut Context<Self>,
    ) {
        self.run_remote_chat_command(
            host_id,
            RemoteCommand::ArtifactReview {
                chat_id,
                artifact_id,
                action: ArtifactReviewAction::Approve,
            },
            cx,
        );
    }

    pub(super) fn stop_remote_subagent(
        &self,
        host_id: DeviceId,
        chat_id: ChatId,
        subagent_id: SubagentId,
        cx: &mut Context<Self>,
    ) {
        self.run_remote_chat_command(
            host_id,
            RemoteCommand::SubagentStop {
                chat_id,
                subagent_id,
            },
            cx,
        );
    }

    pub(super) fn stop_remote_background_task(
        &self,
        host_id: DeviceId,
        chat_id: ChatId,
        task_id: BackgroundTaskId,
        cx: &mut Context<Self>,
    ) {
        self.run_remote_chat_command(
            host_id,
            RemoteCommand::BackgroundTaskStop { chat_id, task_id },
            cx,
        );
    }

    pub(super) fn create_first_remote_chat(
        &mut self,
        host_id: DeviceId,
        workspace_id: WorkspaceId,
        provider_id: ProviderId,
        cx: &mut Context<Self>,
    ) {
        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        let host_select = host_id.clone();

        let task = Tokio::spawn(cx, async move {
            manager
                .create_chat(host_id, workspace_id, provider_id)
                .await
        });

        cx.spawn(async move |this, cx| {
            let res = task.await;

            let _ = this.update(cx, |this, cx| match res {
                Ok(Ok(summary)) => {
                    this.remote_peers.update(cx, |rp, cx| {
                        rp.select_remote_chat(host_select, summary.chat_id, cx);
                    });
                }
                Ok(Err(err)) => this.overlays.toast_err(err.to_string(), None, cx),
                Err(err) => this.overlays.toast_err(err.to_string(), None, cx),
            });
        })
        .detach();
    }

    pub(super) fn retry_remote_chat_attach(
        &mut self,
        host_id: DeviceId,
        chat_id: ChatId,
        cx: &mut Context<Self>,
    ) {
        let (peer_online, peer_epoch) = self
            .remote_peers
            .read(cx)
            .peer(&host_id)
            .map(|p| (p.connection_state.is_online(), p.connection_epoch))
            .unwrap_or((false, 0));

        if !peer_online && let Some(manager) = self.store.read(cx).runtime().remote_peers() {
            manager.retry_peer(host_id.clone());
        }

        self.attach_remote_chat_entry(&host_id, &chat_id, peer_epoch, cx);
        cx.notify();
    }

    pub(super) fn render_remote_status_banner(
        &self,
        host_id: &DeviceId,
        chat_id: &ChatId,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let theme = cx.theme();
        let key = (host_id.clone(), chat_id.clone());
        let attach_err = self.remote_attach_errors.get(&key).cloned();

        let peer_offline_msg = self.remote_peers.read(cx).peer(host_id).and_then(|peer| {
            (!peer.connection_state.is_online())
                .then(|| format!("{} is reconnecting…", peer.host_name))
        });

        let message = attach_err.or(peer_offline_msg)?;
        let retry_host = host_id.clone();
        let retry_chat = chat_id.clone();

        Some(
            h_between_gap(10.0)
                .w_full()
                .px(px(16.0))
                .py(px(7.0))
                .bg(theme.warn.opacity(0.10))
                .border_b_1()
                .border_color(theme.warn.opacity(0.28))
                .child(
                    h_stack(7.0)
                        .flex_min_w_0()
                        .child(
                            Icon::new(IconName::CloudOff)
                                .size(px(13.5))
                                .color(theme.warn),
                        )
                        .child(trunc_text(12.0, theme.fg_primary, message)),
                )
                .child(
                    Button::new("remote-chat-retry-attach", "Retry")
                        .size(UiSize::Xs)
                        .secondary()
                        .on_click(cx.listener(move |this, _ev, _window, cx| {
                            this.retry_remote_chat_attach(
                                retry_host.clone(),
                                retry_chat.clone(),
                                cx,
                            );
                        })),
                )
                .into_any_element(),
        )
    }

    pub(super) fn render_remote_empty_state(
        &self,
        host_id: &DeviceId,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let peer = self.remote_peers.read(cx).peer(host_id).cloned();

        let Some(peer) = peer else {
            return EmptyState::new(IconName::Monitor, "Remote computer unavailable")
                .into_any_element();
        };

        let (badge_label, badge_tone) = remote_peer_connection_badge(&peer.connection_state);

        let first_ws = peer.workspaces.first().map(|w| w.id.clone());

        let first_provider = peer
            .providers
            .iter()
            .find(|p| p.enabled)
            .or_else(|| peer.providers.first())
            .map(|p| p.id.clone());

        let mut actions = h_stack(8.0);

        if let (Some(ws_id), Some(provider_id)) = (first_ws, first_provider)
            && peer.connection_state.is_online()
        {
            let target_host = peer.host_id.clone();

            actions = actions.child(
                Button::new("remote-empty-new-chat", "New Chat")
                    .size(UiSize::Sm)
                    .primary()
                    .icon(IconName::Plus)
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.create_first_remote_chat(
                            target_host.clone(),
                            ws_id.clone(),
                            provider_id.clone(),
                            cx,
                        );
                    })),
            );
        }

        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                v_stack(12.0)
                    .items_center()
                    .child(
                        h_stack(8.0)
                            .child(
                                text_el(15.0, theme.fg_primary, peer.host_name.clone())
                                    .font_weight(FontWeight::SEMIBOLD),
                            )
                            .child(Badge::new(badge_label).tone(badge_tone)),
                    )
                    .child(text_el(
                        12.5,
                        theme.fg_muted,
                        "Select a conversation from the sidebar or start a new chat on this computer.",
                    ))
                    .child(actions),
            )
            .into_any_element()
    }
}
