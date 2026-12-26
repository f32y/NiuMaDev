//! Event handlers for `ChatView`, `MinimapView`, `ComposerView`, and client slash commands.

use std::time::Duration;

use anyhow::Error;
use gpui::{App, AsyncApp, ClipboardItem, Context, SharedString, Window};
use nmd_base::FieldPatch;
use nmd_base::id::{ChatId, ProviderId, WorkspaceId};
use nmd_chat_core::{PrependOutcome, TranscriptStreamKey};
use nmd_chat_ui::{ChatViewEvent, ClientSlashCommand, MinimapEvent, SideCommandType};
use nmd_i18n::tr;
use nmd_protocol::chat::{ArtifactStatus, ChatPhase, is_thought_level_option_id};

use super::super::chat_stream::{prepend_history_page, spawn_load_older_history_page};
use super::super::composer_view::ComposerEvent;
use super::super::settings_helpers::OverlayToastExt;
use super::WorkspaceView;
use super::chat_activity::{derive_chat_activity, first_pending_subagent_label};
use super::chat_session_host::{
    PromptResponsePayload, focus_handle_deferred, reopen_async_question_in_runtime,
};

impl WorkspaceView {
    fn runtime_err_toast<T>(
        &self,
        title: &'static str,
    ) -> impl FnOnce(Result<T, String>, &mut AsyncApp) + 'static + use<T> {
        let overlays = self.overlays.downgrade();
        move |result, async_cx| {
            if let Err(err) = result {
                overlays.toast_err_async(title, Some(SharedString::from(err)), async_cx);
            }
        }
    }

    fn copy_with_toast(
        &self,
        text: impl Into<String>,
        title: SharedString,
        detail: Option<SharedString>,
        cx: &mut App,
    ) {
        cx.write_to_clipboard(ClipboardItem::new_string(text.into()));
        self.overlays.toast_ok(title, detail, cx);
    }

    fn clear_draft_and_focus_composer(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer.update(cx, |c, cx| c.clear_draft(window, cx));
        window.focus(&self.composer.read(cx).input_focus_handle(cx), cx);
    }

    fn active_workspace_id(&self, cx: &App) -> Option<WorkspaceId> {
        self.last_slice
            .active_workspace
            .as_ref()
            .map(|ws| ws.id.clone())
            .or_else(|| self.store.read(cx).active_workspace_id().cloned())
    }

    pub(super) fn handle_chat_view_event(&mut self, event: &ChatViewEvent, cx: &mut Context<Self>) {
        match event {
            ChatViewEvent::CopyText(text) => {
                let msg = tr!(cx, "chat.copied");
                self.copy_with_toast(text.as_ref(), msg, None, cx);
            }
            ChatViewEvent::QuoteSelection(text) => {
                if self
                    .composer
                    .update(cx, |c, cx| c.insert_quote(text.as_ref(), None, cx))
                {
                    let handle = self.composer.read(cx).input_focus_handle(cx);
                    focus_handle_deferred(self.window_handle, handle, true, cx);
                    let msg = tr!(cx, "chat.quoted_to_input");
                    self.overlays.toast_ok(msg, None, cx);
                }
            }
            ChatViewEvent::AskInSideChat(text) => {
                self.open_side_chat_with_optional_quote(Some(text.to_string()), None, cx);
            }
            ChatViewEvent::AddFileReference(raw_path) => {
                self.handle_add_file_reference(raw_path.as_ref(), cx);
            }
            ChatViewEvent::OpenUrl(url) => cx.open_url(url.as_ref()),
            ChatViewEvent::OpenFile(raw_path) => {
                cx.open_with_system(&self.resolve_diff_path(raw_path.as_ref()));
            }
            ChatViewEvent::RevealFile(raw_path) => {
                cx.reveal_path(&self.resolve_diff_path(raw_path.as_ref()));
            }
            ChatViewEvent::OpenImageLightbox(req) => {
                self.overlays
                    .update(cx, |o, cx| o.open_image_lightbox(req.clone(), cx));
            }
            ChatViewEvent::ImageActionNotice(notice) => {
                self.overlays.toast_image_action(notice, cx);
            }
            ChatViewEvent::OpenMermaidLightbox(req) => {
                self.overlays
                    .update(cx, |o, cx| o.open_mermaid_lightbox(req.clone(), cx));
            }
            ChatViewEvent::OpenParentChat(id) => {
                self.store.update(cx, |s, cx| s.select_chat(id, cx));
            }
            ChatViewEvent::OpenSubagent {
                chat_id,
                subagent_id,
            } => self.open_subagent_sheet(chat_id.clone(), subagent_id.clone(), cx),
            ChatViewEvent::StopSubagent {
                chat_id,
                subagent_id,
            } => self.stop_subagent_for_chat(chat_id.clone(), subagent_id.clone(), cx),
            ChatViewEvent::OpenBackgroundTask { chat_id, task_id } => {
                self.open_background_task_sheet(chat_id.clone(), task_id.clone(), cx);
            }
            ChatViewEvent::LoadBackgroundTaskOutput { chat_id, task_id } => {
                self.load_inline_background_task_output(chat_id.clone(), task_id.clone(), cx);
            }
            ChatViewEvent::StopBackgroundTask { chat_id, task_id } => {
                self.stop_background_task_for_chat(chat_id.clone(), task_id.clone(), cx);
            }
            ChatViewEvent::ProceedArtifact {
                chat_id,
                artifact_id,
                title,
                ..
            } => {
                let target_chat = chat_id.clone();

                self.store.read(cx).runtime().set_artifact_status(
                    &target_chat,
                    artifact_id.as_ref(),
                    ArtifactStatus::Approved,
                    cx,
                );

                self.submit_prompt_for_active_chat(
                    Some(&target_chat),
                    format!("Proceed with {}", title.as_ref()),
                    Vec::new(),
                    Vec::new(),
                    false,
                    None,
                    cx,
                );
            }
            ChatViewEvent::OpenArtifact { path, .. } => {
                if let Some(raw_path) = path {
                    cx.open_with_system(&self.resolve_diff_path(raw_path.as_ref()));
                }
            }
            ChatViewEvent::ReopenAsyncQuestion {
                chat_id,
                message_id,
            } => {
                let target_chat = chat_id.clone();
                let weak_self = cx.weak_entity();

                reopen_async_question_in_runtime(
                    &self.store,
                    target_chat.clone(),
                    message_id,
                    cx,
                    move |result, async_cx| {
                        let _ = weak_self.update(async_cx, |this, cx| match result {
                            Ok(req_id) if this.active_chat_id.as_ref() == Some(&target_chat) => {
                                this.composer
                                    .read(cx)
                                    .prompt_cards()
                                    .clone()
                                    .update(cx, |p, cx| p.activate_question(&req_id, cx));
                            }
                            Ok(_) => {}
                            Err(err) => {
                                this.overlays.toast_err(
                                    SharedString::from("Failed to open question"),
                                    Some(SharedString::from(err)),
                                    cx,
                                );
                            }
                        });
                    },
                );
            }
            ChatViewEvent::ForkTurn {
                chat_id,
                turn,
                preview,
                is_latest_turn,
            } => self.overlays.update(cx, |o, cx| {
                o.confirm_fork_turn(chat_id.clone(), *turn, preview.clone(), *is_latest_turn, cx)
            }),
            ChatViewEvent::RewindTurn {
                chat_id,
                turn,
                preview,
                capabilities,
            } => self.overlays.update(cx, |o, cx| {
                o.confirm_rewind_turn(chat_id.clone(), *turn, preview.clone(), *capabilities, cx)
            }),
            ChatViewEvent::LoadOlderHistory {
                chat_id,
                before_index,
                request_epoch,
            } => {
                let Some(pane_weak) = self.cached_pane_weak(chat_id) else {
                    return;
                };

                let runtime = self.store.read(cx).runtime().clone();

                spawn_load_older_history_page(
                    &runtime,
                    pane_weak,
                    chat_id.clone(),
                    *before_index,
                    *request_epoch,
                    cx,
                );
            }
            ChatViewEvent::FindQueryChanged {
                chat_id,
                query,
                case_sensitive,
                before_index,
            } => self.handle_find_query_changed(chat_id, query, *case_sensitive, *before_index, cx),
            ChatViewEvent::LoadEarlierFindMatch {
                chat_id,
                query,
                case_sensitive,
                before_index,
            } => self.handle_load_earlier_find(chat_id, query, *case_sensitive, *before_index, cx),
            ChatViewEvent::SlotsChanged {
                chat_id,
                phase_changed,
                title_changed,
                composer_slots_changed,
                activity_cleared,
            } => self.handle_slots_changed(
                chat_id,
                *phase_changed,
                *title_changed,
                *composer_slots_changed,
                *activity_cleared,
                cx,
            ),
            ChatViewEvent::MetricsChanged { chat_id, metrics } => {
                if self.window_runtime.window_visible
                    && self.active_chat_id.as_ref() == Some(chat_id)
                {
                    let next = metrics.clone();
                    self.status_bar
                        .update(cx, |bar, cx| bar.set_metrics(next, cx));
                }
            }
            ChatViewEvent::PlanDockedChanged { chat_id, docked } => {
                if self.active_chat_id.as_ref() == Some(chat_id) {
                    let docked = *docked;
                    self.composer
                        .update(cx, |c, cx| c.set_plan_docked(docked, cx));
                }
            }
            ChatViewEvent::SubagentsDockedChanged { chat_id, .. } => {
                if self.active_chat_id.as_ref() == Some(chat_id)
                    && let Some(entry) = self.cached_views.get(chat_id)
                {
                    let (slots, docked) = {
                        let p = entry.pane.read(cx);
                        (p.slots().clone(), p.is_subagents_docked())
                    };

                    self.sync_running_items_tray(
                        chat_id,
                        &slots,
                        docked,
                        self.last_slice.chat_width,
                        cx,
                    );
                }
            }
            ChatViewEvent::MinimapChanged { chat_id, state } => {
                if self.active_chat_id.as_ref() == Some(chat_id) {
                    let next = state.clone();
                    self.minimap.update(cx, |m, cx| m.sync_state(next, cx));
                }
            }
            ChatViewEvent::FocusComposer => self.schedule_focus_composer_on_interaction(cx),
            ChatViewEvent::SendToTerminal(code) => {
                let Some(chat_id) = self.active_chat_id.clone() else {
                    return;
                };

                match self
                    .store
                    .update(cx, |s, cx| s.open_or_create_chat_drawer(&chat_id, cx))
                {
                    Ok(summary) => {
                        if let Some(hosted) = self.hosted_terminals.get(&summary.id) {
                            hosted
                                .pane
                                .read(cx)
                                .paste_command_without_executing(code.as_ref());
                            self.schedule_focus_terminal(summary.id, cx);
                        } else {
                            self.terminal_pending_mut(&summary.id).pending_paste =
                                Some(code.to_string());
                        }
                    }
                    Err(err) => {
                        let msg = tr!(cx, "terminal.create_failed");
                        self.overlays
                            .toast_err(msg, Some(err.to_string().into()), cx);
                    }
                }
            }
        }
    }

    fn handle_add_file_reference(&self, raw_path: &str, cx: &mut Context<Self>) {
        let Some(workspace) = self.last_slice.active_workspace.clone() else {
            let msg = tr!(cx, "chat.reference_not_found");
            self.overlays.toast_warn(msg, None, cx);
            return;
        };

        let bridge = self.store.read(cx).runtime().clone();

        let (composer, overlays, window_handle) = (
            self.composer.clone(),
            self.overlays.clone(),
            self.window_handle,
        );

        bridge.resolve_workspace_file_ref(
            workspace,
            raw_path.to_string(),
            cx,
            move |resolved, cx| {
                let Some(file_ref) = resolved else {
                    cx.update(|cx| {
                        let msg = tr!(cx, "chat.reference_not_found");
                        overlays.toast_warn(msg, None, cx);
                    });
                    return;
                };

                let rel_path = file_ref.relative_path.clone();
                let file_ref_win = file_ref.clone();

                let added = window_handle
                    .update(cx, |_, window, cx| {
                        composer.update(cx, |c, cx| {
                            c.add_file_reference(file_ref_win, Some(window), cx)
                        })
                    })
                    .unwrap_or_else(|_| {
                        composer.update(cx, |c, cx| c.add_file_reference(file_ref, None, cx))
                    });

                cx.update(|cx| {
                    if added {
                        let title = tr!(cx, "chat.added_reference", path = rel_path.as_str());
                        overlays.toast_ok(title, None, cx);
                    } else {
                        let msg = tr!(cx, "chat.reference_exists");
                        overlays.toast_info(msg, None, cx);
                    }
                });
            },
        );
    }

    fn handle_find_query_changed(
        &mut self,
        chat_id: &ChatId,
        query: &str,
        case_sensitive: bool,
        before: usize,
        cx: &mut Context<Self>,
    ) {
        if self
            .earlier_find_load_task
            .as_ref()
            .is_some_and(|(id, _)| id == chat_id)
        {
            self.earlier_find_load_task = None;
        }

        let Some(pane_weak) = self.cached_pane_weak(chat_id) else {
            return;
        };

        let query_owned = query.to_string();

        if query_owned.is_empty() || before == 0 {
            self.earlier_find_task = None;
            let _ = pane_weak.update(cx, |p, cx| {
                p.set_earlier_find_match_count(&query_owned, case_sensitive, 0, cx);
            });
            return;
        }

        let bridge = self.store.read(cx).runtime().clone();
        let target_chat = chat_id.clone();

        self.earlier_find_task = Some(cx.spawn(async move |_, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(80))
                .await;

            if let Ok(summary) = bridge
                .find_earlier_chat_matches(&target_chat, before, &query_owned, case_sensitive)
                .await
            {
                let _ = pane_weak.update(cx, |p, cx| {
                    p.set_earlier_find_match_count(
                        &query_owned,
                        case_sensitive,
                        summary.match_count,
                        cx,
                    );
                });
            }
        }));
    }

    fn handle_load_earlier_find(
        &mut self,
        chat_id: &ChatId,
        query: &str,
        case_sensitive: bool,
        before: usize,
        cx: &mut Context<Self>,
    ) {
        self.earlier_find_task = None;
        let reset_prev = self
            .earlier_find_load_task
            .as_ref()
            .is_some_and(|(id, _)| id != chat_id);
        self.cancel_earlier_find_load(reset_prev, cx);

        let Some(pane_weak) = self.cached_pane_weak(chat_id) else {
            return;
        };
        let Ok(request_epoch) = pane_weak.read_with(cx, |pane, _| pane.window_epoch()) else {
            return;
        };

        let bridge = self.store.read(cx).runtime().clone();
        let (target_chat, task_chat, query_owned) =
            (chat_id.clone(), chat_id.clone(), query.to_string());

        let task = cx.spawn(async move |this, cx| {
            let result = async {
                let summary = bridge
                    .find_earlier_chat_matches(&target_chat, before, &query_owned, case_sensitive)
                    .await?;

                let Some(seq) = summary.latest_matching_seq.filter(|&seq| seq >= 0) else {
                    return Ok(None);
                };

                let fut = cx.update(|cx| {
                    bridge.load_history_through_seq(&target_chat, before, seq as usize, cx)
                });

                Ok::<_, Error>(Some(fut.await?))
            }
            .await;

            let _ = pane_weak.update(cx, |pane, cx| match result {
                Ok(Some(prepared)) => {
                    let outcome = prepend_history_page(
                        pane,
                        TranscriptStreamKey::Main(target_chat.clone()),
                        request_epoch,
                        before,
                        prepared,
                        cx,
                    );
                    let loaded = matches!(outcome, PrependOutcome::Prepended { .. });
                    pane.finish_earlier_find_load(loaded, cx);
                }
                Ok(None) | Err(_) => pane.finish_earlier_find_load(false, cx),
            });

            let _ = this.update(cx, |this, _| {
                if this
                    .earlier_find_load_task
                    .as_ref()
                    .is_some_and(|(id, _)| id == &target_chat)
                {
                    this.earlier_find_load_task = None;
                }
            });
        });
        self.earlier_find_load_task = Some((task_chat, task));
    }

    fn handle_slots_changed(
        &mut self,
        chat_id: &ChatId,
        phase_changed: bool,
        title_changed: bool,
        composer_slots_changed: bool,
        activity_cleared: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.cached_views.get(chat_id) else {
            return;
        };

        let (slots, plan_docked, subagents_docked, preview, changed_files, activity_ms) = {
            let p = entry.pane.read(cx);

            (
                p.slots().clone(),
                p.is_plan_docked(),
                p.is_subagents_docked(),
                p.latest_assistant_preview(),
                p.changed_file_count(),
                p.latest_activity_at_ms(),
            )
        };

        let activity = derive_chat_activity(&slots, preview, changed_files);

        let phase_update = phase_changed.then(|| {
            if matches!(
                slots.phase,
                ChatPhase::Ready
                    | ChatPhase::Prompting
                    | ChatPhase::AwaitingPermission
                    | ChatPhase::Idle
            ) && !self
                .chat_states
                .get(chat_id)
                .is_some_and(|s| s.reconnecting_auth)
            {
                self.update_chat_state(chat_id, |s| s.auth_override = None);
            }

            (slots.phase, first_pending_subagent_label(&slots))
        });

        let activity_patch = if activity_cleared && activity_ms.is_none() {
            FieldPatch::Clear
        } else if let Some(ts) = activity_ms {
            FieldPatch::Set(ts)
        } else {
            FieldPatch::Unchanged
        };

        self.store.update(cx, |store, cx| {
            store.sync_chat_slots_batch(
                chat_id,
                activity,
                activity_patch,
                phase_update,
                title_changed.then_some(slots.title.as_str()),
                cx,
            );
        });

        let is_active = self.active_chat_id.as_ref() == Some(chat_id);

        if phase_changed && is_active {
            self.status_bar
                .update(cx, |bar, cx| bar.set_phase(slots.phase, cx));
            self.sync_git_branch_polling(cx);

            if slots.phase == ChatPhase::Ready
                && let Some(chat) = self.last_slice.active_chat.clone()
            {
                if self.window_runtime.window_visible {
                    self.fetch_git_branch(chat.cwd, cx);
                }

                let bridge = self.store.read(cx).runtime().clone();
                let provider_id = chat.provider_id;
                let store_weak = self.store.downgrade();

                cx.spawn(async move |_, cx| {
                    let discovered = bridge.provider_discovered_models(&provider_id).await;

                    if !discovered.is_empty() {
                        let _ = store_weak.update(cx, |s, cx| {
                            s.set_provider_discovered_models(provider_id, discovered, cx);
                        });
                    }
                })
                .detach();
            }
        }

        if self.window_runtime.window_visible
            && (composer_slots_changed || phase_changed)
            && is_active
            && let Some(chat) = self.last_slice.active_chat.clone()
        {
            let is_live = self.store.read(cx).runtime().is_chat_live(chat_id);
            self.sync_composer_from_slots(&chat, is_live, &slots, plan_docked, cx);
        }

        if let Some((id, sheet, _)) = &self.subagent_sheet
            && id == chat_id
        {
            sheet.clone().update(cx, |sheet, cx| {
                sheet.sync_parent_slots(
                    slots.subagents.clone().unwrap_or_default(),
                    slots.pending_permissions.clone(),
                    slots.pending_questions.clone().unwrap_or_default(),
                    slots.pending_url_elicitations.clone().unwrap_or_default(),
                    cx,
                );
            });
        }

        if let Some((id, sheet, _)) = &self.background_task_sheet
            && id == chat_id
        {
            let task_id = sheet.read(cx).task_id().clone();

            if let Some(task) = slots
                .background_tasks
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .find(|t| t.task_id == task_id)
                .cloned()
            {
                sheet.clone().update(cx, |s, cx| s.sync_task(task, cx));
            }
        }

        if is_active {
            self.sync_running_items_tray(
                chat_id,
                &slots,
                subagents_docked,
                self.last_slice.chat_width,
                cx,
            );
        }
    }

    pub(super) fn handle_minimap_event(&mut self, event: &MinimapEvent, cx: &mut Context<Self>) {
        let Some(active_chat_id) = self.active_chat_id.clone() else {
            return;
        };
        let Some(pane) = self.active_chat_pane() else {
            return;
        };

        match event {
            MinimapEvent::ScrollWheel(delta) => {
                let delta = *delta;
                pane.update(cx, |p, cx| p.scroll_by_wheel(delta, cx));
            }
            MinimapEvent::JumpToTurn {
                turn_index,
                item_id,
                seq,
                row_index,
            } => {
                self.schedule_focus_composer_on_interaction(cx);

                if let Some(ix) = *row_index {
                    self.minimap_jump_task = None;
                    pane.update(cx, |p, cx| p.jump_to_turn_row(*turn_index, ix, cx));
                    return;
                }

                let Some(target_seq) = *seq else {
                    return;
                };

                let before_index = pane.read(cx).cursor().start_index;
                let target_item_id = item_id.clone();

                self.minimap_jump_task = Some(self.spawn_history_jump_load(
                    active_chat_id,
                    before_index,
                    target_seq,
                    pane.downgrade(),
                    true,
                    move |p, cx| _ = p.jump_to_item_id(&target_item_id, cx),
                    cx,
                ));
            }
        }
    }

    pub(super) fn handle_composer_event(
        &mut self,
        event: &ComposerEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ComposerEvent::HeightChanged(next_height) => {
                if (f32::from(self.composer_height) - f32::from(*next_height)).abs() > 0.5 {
                    self.composer_height = *next_height;
                    cx.notify();
                }
            }
            ComposerEvent::SubmitPrompt {
                text,
                attachments,
                references,
                steer,
            } => self.submit_prompt_for_active_chat(
                None,
                text.clone(),
                attachments.clone(),
                references.clone(),
                *steer,
                Some(window),
                cx,
            ),
            ComposerEvent::ConfirmCacheExpiredSubmit {
                text,
                attachments,
                references,
                steer,
                elapsed_ms,
                ttl_minutes,
            } => {
                if let Some(chat_id) = self.active_chat_id.clone()
                    && !self.overlays.read(cx).is_confirm_open()
                {
                    self.overlays.update(cx, |o, cx| {
                        o.confirm_cache_expired_send(
                            chat_id,
                            text.clone(),
                            attachments.clone(),
                            references.clone(),
                            *steer,
                            *elapsed_ms,
                            *ttl_minutes,
                            cx,
                        );
                    });
                }
            }
            ComposerEvent::ExecuteClientCommand(command) => {
                self.handle_client_slash_command(command, window, cx);
            }
            ComposerEvent::AttachmentError { title, detail } => {
                self.overlays.toast_warn(title.clone(), detail.clone(), cx);
            }
            ComposerEvent::SelectProvider(provider_id) => {
                self.handle_select_provider(provider_id, cx);
            }
            ComposerEvent::SetConfigOption { config_id, value } => {
                self.handle_set_session_option(Some(config_id), value, cx);
            }
            ComposerEvent::SetMode(mode_id) => self.handle_set_session_option(None, mode_id, cx),
            ComposerEvent::ReconnectAuth => self.reconnect_active_chat_after_auth(cx),
            ComposerEvent::OpenProviderSettings(id) => {
                self.overlays
                    .update(cx, |o, cx| o.open_provider_settings(id.clone(), cx));
            }
            ComposerEvent::CopyAuthCommand(cmd) => {
                let msg = tr!(cx, "auth_required.command_copied");
                self.copy_with_toast(cmd.clone(), msg, Some(SharedString::from(cmd.clone())), cx);
            }
            ComposerEvent::CopySnippet(snippet) => {
                let msg = tr!(cx, "chat.copied");
                self.copy_with_toast(snippet.as_ref(), msg, None, cx);
            }
            ComposerEvent::OpenImageLightbox(req) => {
                self.overlays
                    .update(cx, |o, cx| o.open_image_lightbox(req.clone(), cx));
            }
            ComposerEvent::SetQueuedPromptEditing {
                chat_id,
                item_id,
                editing,
            } => {
                if let Some(target) = chat_id.clone().or_else(|| self.active_chat_id.clone()) {
                    let bridge = self.store.read(cx).runtime().clone();

                    bridge.set_queued_prompt_editing(
                        target,
                        item_id.clone(),
                        *editing,
                        cx,
                        self.runtime_err_toast("Failed to update queued message state"),
                    );
                }
            }
            _ => {
                if let Some((req_id, payload)) = PromptResponsePayload::from_composer_event(event) {
                    self.dispatch_prompt_response(
                        self.active_chat_id.clone(),
                        req_id,
                        payload,
                        true,
                        cx,
                    );
                } else {
                    self.dispatch_active_chat_composer_event(event, cx);
                }
            }
        }
    }

    fn dispatch_active_chat_composer_event(
        &mut self,
        event: &ComposerEvent,
        cx: &mut Context<Self>,
    ) {
        let Some(chat_id) = self.active_chat_id.clone() else {
            return;
        };

        let bridge = self.store.read(cx).runtime().clone();

        match event {
            ComposerEvent::CancelTurn => {
                if !self.cancel_pending_trust_check(&chat_id, cx) {
                    self.dispatch_cancel_turn(chat_id, cx);
                }
            }
            ComposerEvent::OpenSubagent(id) => self.open_subagent_sheet(chat_id, id.clone(), cx),
            ComposerEvent::RemoveQueuedPrompt(id) => bridge.remove_queued_prompt(&chat_id, id, cx),
            ComposerEvent::PauseQueue => bridge.pause_queue(&chat_id, cx),
            ComposerEvent::ClearQueue => bridge.clear_queue(&chat_id, cx),
            ComposerEvent::MoveQueuedPrompt { item_id, delta } => {
                bridge.move_queued_prompt(&chat_id, item_id, *delta, cx);
            }
            ComposerEvent::UpdateQueuedPrompt {
                item_id,
                text,
                attachments,
                references,
            } => bridge.update_queued_prompt(
                chat_id,
                item_id.clone(),
                text.clone(),
                attachments.clone(),
                references.clone(),
                cx,
                self.runtime_err_toast("Failed to save queued message"),
            ),
            ComposerEvent::SteerQueuedPrompt(id) => bridge.steer_queued_prompt(
                chat_id,
                id.clone(),
                cx,
                self.runtime_err_toast("Failed to send queued message"),
            ),
            ComposerEvent::ResumeQueue => {
                bridge.resume_queue(
                    chat_id,
                    cx,
                    self.runtime_err_toast("Failed to resume queue"),
                );
            }
            _ => {}
        }
    }

    fn handle_select_provider(&mut self, provider_id: &ProviderId, cx: &mut Context<Self>) {
        let Some(chat_id) = self.active_chat_id.clone() else {
            return;
        };

        match self.store.update(cx, |s, cx| {
            s.switch_chat_provider(&chat_id, provider_id, cx)
        }) {
            Ok(false) => {}
            Ok(true) => {
                let had_auth = self.chat_states.get_mut(&chat_id).is_some_and(|state| {
                    let had = state.auth_override.take().is_some() || state.reconnecting_auth;
                    state.reconnecting_auth = false;
                    had
                });

                self.prune_chat_state_if_empty(&chat_id);

                if had_auth {
                    self.set_chat_phase(&chat_id, ChatPhase::Idle, cx);
                    self.sync_composer_for_active_chat(cx);
                }
            }
            Err(err) => {
                self.overlays.toast_err(
                    "Could not switch provider",
                    Some(SharedString::from(err.to_string())),
                    cx,
                );
            }
        }
    }

    fn handle_set_session_option(
        &mut self,
        config_id: Option<&str>,
        value: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(chat) = self.last_slice.active_chat.clone() else {
            return;
        };

        let is_mode = config_id.is_none_or(|id| id.eq_ignore_ascii_case("mode"));

        if is_mode && self.active_chat_effective_phase(&chat, cx).is_working() {
            return;
        }

        let bridge = self.store.read(cx).runtime().clone();
        let is_prestart =
            !bridge.is_chat_live(&chat.chat_id) && !self.composer.read(cx).is_live_session();

        if is_prestart {
            match config_id {
                Some(config_id) => {
                    let options = self.composer.read(cx).session_config_options();
                    let is_thought = is_thought_level_option_id(config_id)
                        || options
                            .iter()
                            .any(|o| o.id.eq_ignore_ascii_case(config_id) && o.is_thought_level());

                    if is_thought
                        && let Some(model) = options
                            .iter()
                            .find(|o| o.is_model())
                            .map(|o| o.current_value.trim().to_string())
                            .filter(|v| !v.is_empty())
                    {
                        bridge.record_manual_thought_level(&chat.provider_id, &model, value);
                    }

                    bridge.queue_pending_config_option(
                        &chat.chat_id,
                        config_id.to_string(),
                        value.to_string(),
                    );
                }
                None => bridge.queue_pending_mode(&chat.chat_id, value.to_string()),
            }

            self.sync_composer_for_active_chat(cx);

            return;
        }

        match config_id {
            Some(config_id) => bridge.set_config_option(
                chat.chat_id,
                config_id.to_string(),
                value.to_string(),
                cx,
                self.runtime_err_toast("Failed to update option"),
            ),
            None => bridge.set_mode(
                chat.chat_id,
                value.to_string(),
                cx,
                self.runtime_err_toast("Failed to switch mode"),
            ),
        }
    }

    pub(super) fn handle_client_slash_command(
        &mut self,
        command: &ClientSlashCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match command {
            ClientSlashCommand::Reset(_) => {
                let Some(chat_id) = self.active_chat_id.clone() else {
                    return;
                };

                match self.store.update(cx, |s, cx| s.reset_chat(&chat_id, cx)) {
                    Ok(_) => {
                        self.cached_views.remove(&chat_id);
                        self.chat_states.remove(&chat_id);

                        if self
                            .subagent_sheet
                            .as_ref()
                            .is_some_and(|(id, _, _)| id == &chat_id)
                        {
                            self.subagent_sheet = None;
                        }

                        self.clear_draft_and_focus_composer(window, cx);
                    }
                    Err(err) => {
                        let msg = tr!(cx, "composer.reset_failed");
                        self.overlays
                            .toast_err(msg, Some(SharedString::from(err.to_string())), cx);
                    }
                }
            }
            ClientSlashCommand::Fork => {
                let Some(chat_id) = self.active_chat_id.clone() else {
                    return;
                };

                let task = self.store.update(cx, |s, cx| s.fork_chat(&chat_id, cx));
                let window_handle = window.window_handle();

                cx.spawn(async move |this, cx| match task.await {
                    Ok(_) => {
                        let _ = window_handle.update(cx, |_, window, cx| {
                            let _ = this.update(cx, |this, cx| {
                                this.clear_draft_and_focus_composer(window, cx);
                            });
                        });
                    }
                    Err(err) => {
                        let _ = this.update(cx, |this, cx| {
                            let msg = tr!(cx, "composer.fork_failed");
                            this.overlays.toast_err(
                                msg,
                                Some(SharedString::from(err.to_string())),
                                cx,
                            );
                        });
                    }
                })
                .detach();
            }
            ClientSlashCommand::Resume => {
                let source = self
                    .active_chat_id
                    .clone()
                    .or_else(|| self.store.read(cx).active_chat_id().cloned());

                if let Some(ws_id) = self.active_workspace_id(cx) {
                    self.overlays
                        .update(cx, |o, cx| o.open_resume_session(ws_id, source, cx));
                }
            }
            ClientSlashCommand::Import => {
                let ws_id = self.active_workspace_id(cx);
                self.overlays
                    .update(cx, |o, cx| o.open_external_sessions_settings(ws_id, cx));
            }
            ClientSlashCommand::SideChat { ty, prompt } => {
                let Some(parent_chat_id) = self.active_chat_id.clone() else {
                    return;
                };

                self.composer.update(cx, |c, cx| c.clear_draft(window, cx));
                let trimmed = prompt.trim().to_string();

                let reusable = (*ty == SideCommandType::Side
                    && (trimmed.is_empty()
                        || !self.right_sidebar.read(cx).active_side_chat_working(cx)))
                .then(|| {
                    self.store
                        .read(cx)
                        .right_panel_state(&parent_chat_id)
                        .active_side_chat_id()
                        .cloned()
                })
                .flatten();

                if let Some(side_id) = reusable {
                    self.store.update(cx, |s, cx| {
                        s.set_right_panel_open(&parent_chat_id, true, cx)
                    });
                    self.right_sidebar.update(cx, |p, cx| {
                        p.queue_prompt_for_side_chat(side_id, trimmed, window, cx);
                    });

                    return;
                }

                self.spawn_create_side_chat(
                    parent_chat_id,
                    window.window_handle(),
                    move |this, entry, window, cx| {
                        this.right_sidebar.update(cx, |p, cx| {
                            p.queue_prompt_for_side_chat(entry.chat_id, trimmed, window, cx);
                        });
                    },
                    |_, _| {},
                    cx,
                );
            }
        }
    }
}
