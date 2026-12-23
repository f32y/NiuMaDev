//! Event handlers for `ChatView`, `MinimapView`, `ComposerView`, and client slash commands.

use std::time::Duration;

use gpui::{ClipboardItem, Context, SharedString, Window};
use nmd_base::FieldPatch;
use nmd_chat_ui::{ChatViewEvent, ClientSlashCommand, MinimapEvent, SideCommandKind};
use nmd_i18n::tr;
use nmd_protocol::chat::{ArtifactStatus, ChatPhase, is_thought_level_option_id};

use super::super::composer_view::ComposerEvent;
use super::super::settings_helpers::OverlayToastExt;
use super::WorkspaceView;
use super::chat_activity::{derive_chat_activity, first_pending_subagent_label};
use crate::app_runtime::HISTORY_PAGE_SIZE;

impl WorkspaceView {
    pub(super) fn handle_chat_view_event(&mut self, event: &ChatViewEvent, cx: &mut Context<Self>) {
        match event {
            ChatViewEvent::CopyText(text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));

                let msg = tr!(cx, "chat.copied");

                self.overlays.toast_ok(msg, None, cx);
            }
            ChatViewEvent::QuoteSelection(text) => {
                let text = text.clone();
                let composer = self.composer.clone();
                let overlays = self.overlays.clone();

                let inserted = composer.update(cx, |composer, cx| {
                    composer.insert_quote(text.as_ref(), None, cx)
                });

                if inserted {
                    let focus_handle = composer.read(cx).input_focus_handle(cx);

                    cx.defer(move |cx| {
                        if let Some(handle) = cx
                            .active_window()
                            .or_else(|| cx.windows().into_iter().next())
                        {
                            let _ = handle.update(cx, |_root, window, cx| {
                                window.notify_text_input_changed(&focus_handle);
                                window.focus(&focus_handle, cx);
                            });
                        }
                    });

                    let msg = tr!(cx, "chat.quoted_to_input");

                    overlays.toast_ok(msg, None, cx);
                }
            }
            ChatViewEvent::AskInSideChat(text) => {
                self.open_side_chat_with_optional_quote(Some(text.to_string()), None, cx);
            }
            ChatViewEvent::AddFileReference(raw_path) => {
                let Some(workspace) = self.last_slice.active_workspace.clone() else {
                    let msg = tr!(cx, "chat.reference_not_found");

                    self.overlays.toast_warn(msg, None, cx);

                    return;
                };

                let bridge = self.store.read(cx).runtime().clone();
                let composer = self.composer.clone();
                let overlays = self.overlays.clone();
                let raw_path = raw_path.to_string();

                bridge.resolve_workspace_file_ref(workspace, raw_path, cx, move |resolved, cx| {
                    let Some(file_ref) = resolved else {
                        cx.update(|cx| {
                            let msg = tr!(cx, "chat.reference_not_found");

                            overlays.toast_warn(msg, None, cx);
                        });

                        return;
                    };

                    let rel_path = file_ref.relative_path.clone();

                    let win_handle = cx.update(|cx| {
                        cx.active_window()
                            .or_else(|| cx.windows().into_iter().next())
                    });

                    let added = if let Some(handle) = win_handle {
                        handle
                            .update(cx, |_root, window, cx| {
                                composer.update(cx, |composer, cx| {
                                    composer.add_file_reference(file_ref, Some(window), cx)
                                })
                            })
                            .unwrap_or(false)
                    } else {
                        composer.update(cx, |composer, cx| {
                            composer.add_file_reference(file_ref, None, cx)
                        })
                    };

                    cx.update(|cx| {
                        if added {
                            let title = tr!(cx, "chat.added_reference", path = rel_path.as_str());

                            overlays.toast_ok(title, None, cx);
                        } else {
                            let msg = tr!(cx, "chat.reference_exists");

                            overlays.toast_info(msg, None, cx);
                        }
                    });
                });
            }
            ChatViewEvent::OpenUrl(url) => {
                cx.open_url(url.as_ref());
            }
            ChatViewEvent::OpenFile(raw_path) => {
                let resolved = self.resolve_diff_path(raw_path.as_ref());

                cx.open_with_system(&resolved);
            }
            ChatViewEvent::RevealFile(raw_path) => {
                let resolved = self.resolve_diff_path(raw_path.as_ref());

                cx.reveal_path(&resolved);
            }
            ChatViewEvent::OpenImageLightbox(request) => {
                let request = request.clone();

                self.overlays.update(cx, |overlays, cx| {
                    overlays.open_image_lightbox(request, cx);
                });
            }
            ChatViewEvent::ImageActionNotice(notice) => {
                self.overlays.toast_image_action(notice, cx);
            }
            ChatViewEvent::OpenMermaidLightbox(request) => {
                let request = request.clone();

                self.overlays.update(cx, |overlays, cx| {
                    overlays.open_mermaid_lightbox(request, cx);
                });
            }
            ChatViewEvent::OpenParentChat(parent_chat_id) => {
                let parent_chat_id = parent_chat_id.clone();

                self.store.update(cx, |store, cx| {
                    store.select_chat(&parent_chat_id, cx);
                });
            }
            ChatViewEvent::OpenSubagent {
                chat_id,
                subagent_id,
            } => {
                self.open_subagent_sheet(chat_id.clone(), subagent_id.clone(), cx);
            }
            ChatViewEvent::StopSubagent {
                chat_id,
                subagent_id,
            } => {
                self.stop_subagent_for_chat(chat_id.clone(), subagent_id.clone(), cx);
            }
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
                let target_artifact = artifact_id.clone();
                let prompt_text = format!("Proceed with {}", title.as_ref());
                let bridge = self.store.read(cx).runtime().clone();

                bridge.set_artifact_status(
                    &target_chat,
                    target_artifact.as_ref(),
                    ArtifactStatus::Approved,
                    cx,
                );

                self.submit_prompt_for_active_chat(
                    Some(&target_chat),
                    prompt_text,
                    Vec::new(),
                    Vec::new(),
                    false,
                    None,
                    cx,
                );
            }
            ChatViewEvent::OpenArtifact { path, .. } => {
                if let Some(raw_path) = path {
                    let resolved = self.resolve_diff_path(raw_path.as_ref());

                    cx.open_with_system(&resolved);
                }
            }
            ChatViewEvent::ReopenAsyncQuestion {
                chat_id,
                message_id,
            } => {
                let target_chat = chat_id.clone();
                let target_msg = message_id.to_string();
                let request_id = nmd_chat_core::async_question_request_id(&target_msg);
                let bridge = self.store.read(cx).runtime().clone();
                let weak_self = cx.weak_entity();

                bridge.reopen_async_question(
                    target_chat.clone(),
                    target_msg,
                    cx,
                    move |result, async_cx| {
                        let _ = weak_self.update(async_cx, |this, cx| match result {
                            Ok(()) => {
                                if this.active_chat_id.as_ref() == Some(&target_chat) {
                                    this.composer.update(cx, |composer, cx| {
                                        composer.activate_question(&request_id, cx);
                                    });
                                }
                            }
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
            } => {
                let chat_id = chat_id.clone();
                let turn = *turn;
                let preview = preview.clone();
                let is_latest_turn = *is_latest_turn;

                self.overlays.update(cx, |overlays, cx| {
                    overlays.confirm_fork_turn(chat_id, turn, preview, is_latest_turn, cx);
                });
            }
            ChatViewEvent::RewindTurn {
                chat_id,
                turn,
                preview,
                capabilities,
            } => {
                let chat_id = chat_id.clone();
                let turn = *turn;
                let preview = preview.clone();
                let capabilities = *capabilities;

                self.overlays.update(cx, |overlays, cx| {
                    overlays.confirm_rewind_turn(chat_id, turn, preview, capabilities, cx);
                });
            }
            ChatViewEvent::LoadOlderHistory {
                chat_id,
                before_index,
            } => {
                let bridge = self.store.read(cx).runtime().clone();
                let target_chat = chat_id.clone();
                let before = *before_index;

                let pane_weak = self
                    .cached_views
                    .get(&target_chat)
                    .map(|entry| entry.pane.downgrade());

                let Some(pane_weak) = pane_weak else {
                    return;
                };

                let load_fut =
                    bridge.load_history_page(&target_chat, before, HISTORY_PAGE_SIZE, cx);

                cx.spawn(async move |_this, cx| match load_fut.await {
                    Ok(prepared) => {
                        let _ = pane_weak.update(cx, |pane, cx| {
                            pane.prepend_preparsed_history_page(
                                prepared.prepared_items,
                                prepared.start_index,
                                prepared.total_items,
                                cx,
                            );
                        });
                    }
                    Err(_) => {
                        let _ = pane_weak.update(cx, |pane, cx| {
                            pane.mark_history_load_failed(cx);
                        });
                    }
                })
                .detach();
            }
            ChatViewEvent::FindQueryChanged {
                chat_id,
                query,
                case_sensitive,
                before_index,
            } => {
                if self
                    .earlier_find_load_task
                    .as_ref()
                    .is_some_and(|(id, _)| id == chat_id)
                {
                    self.earlier_find_load_task = None;
                }

                let bridge = self.store.read(cx).runtime().clone();
                let target_chat = chat_id.clone();
                let query_owned = query.clone();
                let case_sensitive = *case_sensitive;
                let before = *before_index;

                let Some(pane_weak) = self
                    .cached_views
                    .get(&target_chat)
                    .map(|entry| entry.pane.downgrade())
                else {
                    return;
                };

                if query_owned.is_empty() || before == 0 {
                    self.earlier_find_task = None;

                    let _ = pane_weak.update(cx, |pane, cx| {
                        pane.set_earlier_find_match_count(&query_owned, case_sensitive, 0, cx);
                    });

                    return;
                }

                self.earlier_find_task = Some(cx.spawn(async move |_this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(80))
                        .await;

                    if let Ok(summary) = bridge
                        .find_earlier_chat_matches(
                            &target_chat,
                            before,
                            &query_owned,
                            case_sensitive,
                        )
                        .await
                    {
                        let _ = pane_weak.update(cx, |pane, cx| {
                            pane.set_earlier_find_match_count(
                                &query_owned,
                                case_sensitive,
                                summary.match_count,
                                cx,
                            );
                        });
                    }
                }));
            }
            ChatViewEvent::LoadEarlierFindMatch {
                chat_id,
                query,
                case_sensitive,
                before_index,
            } => {
                self.earlier_find_task = None;

                let reset_previous = self
                    .earlier_find_load_task
                    .as_ref()
                    .is_some_and(|(id, _)| id != chat_id);

                self.cancel_earlier_find_load(reset_previous, cx);

                let bridge = self.store.read(cx).runtime().clone();
                let target_chat = chat_id.clone();
                let query_owned = query.clone();
                let case_sensitive = *case_sensitive;
                let before = *before_index;

                let Some(pane_weak) = self
                    .cached_views
                    .get(&target_chat)
                    .map(|entry| entry.pane.downgrade())
                else {
                    return;
                };

                let task_chat = target_chat.clone();

                let task = cx.spawn(async move |this, cx| {
                    let result = async {
                        let summary = bridge
                            .find_earlier_chat_matches(
                                &target_chat,
                                before,
                                &query_owned,
                                case_sensitive,
                            )
                            .await?;

                        let Some(target_seq) = summary.latest_matching_seq.filter(|&seq| seq >= 0)
                        else {
                            return Ok(None);
                        };

                        let load_fut = cx.update(|cx| {
                            bridge.load_history_through_seq(
                                &target_chat,
                                before,
                                target_seq as usize,
                                cx,
                            )
                        });

                        let prepared = load_fut.await?;

                        Ok::<_, anyhow::Error>(Some(prepared))
                    }
                    .await;

                    match result {
                        Ok(Some(prepared)) => {
                            let _ = pane_weak.update(cx, |pane, cx| {
                                pane.prepend_preparsed_history_page(
                                    prepared.prepared_items,
                                    prepared.start_index,
                                    prepared.total_items,
                                    cx,
                                );

                                pane.finish_earlier_find_load(true, cx);
                            });
                        }
                        Ok(None) | Err(_) => {
                            let _ = pane_weak.update(cx, |pane, cx| {
                                pane.finish_earlier_find_load(false, cx);
                            });
                        }
                    }

                    let _ = this.update(cx, |this, _cx| {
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
            ChatViewEvent::SlotsChanged {
                chat_id,
                phase_changed,
                title_changed,
                composer_slots_changed,
                activity_cleared,
            } => {
                let Some(entry) = self.cached_views.get(chat_id) else {
                    return;
                };

                let (slots, plan_docked, latest_preview, changed_files, latest_activity_at_ms) = {
                    let pane_ref = entry.pane.read(cx);

                    (
                        pane_ref.slots().clone(),
                        pane_ref.is_plan_docked(),
                        pane_ref.latest_assistant_preview(),
                        pane_ref.changed_file_count(),
                        pane_ref.latest_activity_at_ms(),
                    )
                };

                let activity = derive_chat_activity(&slots, latest_preview, changed_files);

                let phase_update = if *phase_changed {
                    let phase = slots.phase;

                    if matches!(
                        phase,
                        ChatPhase::Ready
                            | ChatPhase::Prompting
                            | ChatPhase::AwaitingPermission
                            | ChatPhase::Idle
                    ) && !self
                        .chat_states
                        .get(chat_id)
                        .is_some_and(|s| s.reconnecting_auth)
                    {
                        if let Some(state) = self.chat_states.get_mut(chat_id) {
                            state.auth_override = None;
                        }

                        self.prune_chat_state_if_empty(chat_id);
                    }

                    Some((phase, first_pending_subagent_label(&slots)))
                } else {
                    None
                };

                let title_update = title_changed.then_some(slots.title.as_str());

                let last_activity_patch = if *activity_cleared && latest_activity_at_ms.is_none() {
                    FieldPatch::Clear
                } else if let Some(ts) = latest_activity_at_ms {
                    FieldPatch::Set(ts)
                } else {
                    FieldPatch::Unchanged
                };

                self.store.update(cx, |store, cx| {
                    store.sync_chat_slots_batch(
                        chat_id,
                        activity,
                        last_activity_patch,
                        phase_update,
                        title_update,
                        cx,
                    );
                });

                if *phase_changed {
                    let phase = slots.phase;

                    if self.active_chat_id.as_ref() == Some(chat_id) {
                        self.status_bar.update(cx, |bar, cx| {
                            bar.set_phase(phase, cx);
                        });

                        self.sync_git_branch_polling(cx);
                    }

                    if phase == ChatPhase::Ready
                        && self.active_chat_id.as_ref() == Some(chat_id)
                        && let Some(chat) = self.last_slice.active_chat.clone()
                    {
                        if self.window_visible {
                            self.fetch_git_branch(chat.cwd, cx);
                        }

                        let bridge = self.store.read(cx).runtime().clone();
                        let provider_id = chat.provider_id.clone();
                        let store_weak = self.store.downgrade();

                        cx.spawn(async move |_this, cx| {
                            let discovered = bridge.provider_discovered_models(&provider_id).await;

                            if !discovered.is_empty() {
                                let _ = store_weak.update(cx, |store, cx| {
                                    store.set_provider_discovered_models(
                                        provider_id,
                                        discovered,
                                        cx,
                                    );
                                });
                            }
                        })
                        .detach();
                    }
                }

                if self.window_visible
                    && (*composer_slots_changed || *phase_changed)
                    && self.active_chat_id.as_ref() == Some(chat_id)
                    && let Some(chat) = self.last_slice.active_chat.as_ref()
                {
                    let is_live = self.store.read(cx).runtime().is_chat_live(chat_id);

                    let next_state =
                        self.build_composer_session_state(chat, is_live, &slots, plan_docked, cx);

                    self.composer.update(cx, |composer, cx| {
                        composer.sync_session(next_state, cx);
                    });
                }

                if let Some((sheet_chat_id, sheet, _)) = &self.subagent_sheet
                    && sheet_chat_id == chat_id
                {
                    let sheet = sheet.clone();

                    sheet.update(cx, |sheet, cx| {
                        sheet.sync_parent_slots(
                            slots.subagents.clone().unwrap_or_default(),
                            slots.pending_permissions.clone(),
                            slots.pending_questions.clone().unwrap_or_default(),
                            slots.pending_url_elicitations.clone().unwrap_or_default(),
                            cx,
                        );
                    });
                }

                if let Some((sheet_chat_id, sheet, _)) = &self.background_task_sheet
                    && sheet_chat_id == chat_id
                {
                    let task_id = sheet.read(cx).task_id().clone();

                    if let Some(updated_task) = slots
                        .background_tasks
                        .as_deref()
                        .unwrap_or(&[])
                        .iter()
                        .find(|t| t.task_id == task_id)
                        .cloned()
                    {
                        let sheet = sheet.clone();

                        sheet.update(cx, |sheet, cx| {
                            sheet.sync_task(updated_task, cx);
                        });
                    }
                }

                if self.active_chat_id.as_ref() == Some(chat_id) {
                    let subagents_docked = self
                        .cached_views
                        .get(chat_id)
                        .is_some_and(|entry| entry.pane.read(cx).is_subagents_docked());

                    let chat_width = self.last_slice.chat_width;

                    self.sync_running_items_tray(chat_id, &slots, subagents_docked, chat_width, cx);
                }
            }
            ChatViewEvent::MetricsChanged { chat_id, metrics } => {
                if self.window_visible && self.active_chat_id.as_ref() == Some(chat_id) {
                    let next = metrics.clone();

                    self.status_bar.update(cx, |bar, cx| {
                        bar.set_metrics(next, cx);
                    });
                }
            }
            ChatViewEvent::PlanDockedChanged { chat_id, docked } => {
                if self.active_chat_id.as_ref() == Some(chat_id) {
                    let next_docked = *docked;

                    self.composer.update(cx, |composer, cx| {
                        composer.set_plan_docked(next_docked, cx);
                    });
                }
            }
            ChatViewEvent::SubagentsDockedChanged { chat_id, .. } => {
                if self.active_chat_id.as_ref() == Some(chat_id)
                    && let Some(entry) = self.cached_views.get(chat_id)
                {
                    let (slots, subagents_docked) = {
                        let pane_ref = entry.pane.read(cx);

                        (pane_ref.slots().clone(), pane_ref.is_subagents_docked())
                    };

                    let chat_width = self.last_slice.chat_width;

                    self.sync_running_items_tray(chat_id, &slots, subagents_docked, chat_width, cx);
                }
            }
            ChatViewEvent::MinimapChanged { chat_id, state } => {
                if self.active_chat_id.as_ref() == Some(chat_id) {
                    let next_state = state.clone();

                    self.minimap.update(cx, |minimap, cx| {
                        minimap.sync_state(next_state, cx);
                    });
                }
            }
            ChatViewEvent::FocusComposer => {
                self.schedule_focus_composer_on_interaction(cx);
            }
            ChatViewEvent::SendToTerminal(code) => {
                let Some(chat_id) = self.active_chat_id.clone() else {
                    return;
                };

                let drawer = self.store.update(cx, |store, cx| {
                    store.open_or_create_chat_drawer(&chat_id, cx)
                });

                match drawer {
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

    pub(super) fn handle_minimap_event(&mut self, event: &MinimapEvent, cx: &mut Context<Self>) {
        let Some(active_chat_id) = self.active_chat_id.clone() else {
            return;
        };

        let Some(pane) = self
            .cached_views
            .get(&active_chat_id)
            .map(|entry| entry.pane.clone())
        else {
            return;
        };

        match event {
            MinimapEvent::ScrollWheel(delta) => {
                let delta = *delta;

                pane.update(cx, |pane, cx| {
                    pane.scroll_by_wheel(delta, cx);
                });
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

                    pane.update(cx, |pane, cx| {
                        pane.jump_to_turn_row(*turn_index, ix, cx);
                    });

                    return;
                }

                let Some(target_seq) = *seq else {
                    return;
                };

                let before_index = pane.read(cx).cursor().start_index;
                let bridge = self.store.read(cx).runtime().clone();
                let target_chat = active_chat_id.clone();
                let target_item_id = item_id.clone();
                let pane_weak = pane.downgrade();

                let load_fut =
                    bridge.load_history_through_seq(&target_chat, before_index, target_seq, cx);

                self.minimap_jump_task = Some(cx.spawn(async move |this, cx| {
                    let result = load_fut.await;

                    let _ = this.update(cx, |this, cx| {
                        this.minimap.update(cx, |minimap, cx| {
                            minimap.set_pending_jump(None, cx);
                        });
                    });

                    if let Ok(prepared) = result {
                        let _ = pane_weak.update(cx, |pane, cx| {
                            pane.prepend_preparsed_history_page(
                                prepared.prepared_items,
                                prepared.start_index,
                                prepared.total_items,
                                cx,
                            );

                            pane.jump_to_item_id(&target_item_id, cx);
                        });
                    }
                }));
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
            } => {
                self.submit_prompt_for_active_chat(
                    None,
                    text.clone(),
                    attachments.clone(),
                    references.clone(),
                    *steer,
                    Some(window),
                    cx,
                );
            }
            ComposerEvent::ConfirmCacheExpiredSubmit {
                text,
                attachments,
                references,
                steer,
                elapsed_ms,
                ttl_minutes,
            } => {
                let Some(chat_id) = self.active_chat_id.clone() else {
                    return;
                };

                if self.overlays.read(cx).is_confirm_open() {
                    return;
                }

                self.overlays.update(cx, |overlays, cx| {
                    overlays.confirm_cache_expired_send(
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
            ComposerEvent::ExecuteClientCommand(command) => {
                self.handle_client_slash_command(command, window, cx);
            }
            ComposerEvent::AttachmentError { title, detail } => {
                self.overlays.toast_warn(title.clone(), detail.clone(), cx);
            }
            ComposerEvent::CancelTurn => {
                let Some(chat_id) = self.active_chat_id.clone() else {
                    return;
                };

                if self.cancel_pending_trust_check(&chat_id, cx) {
                    return;
                }

                self.dispatch_cancel_turn(chat_id, cx);
            }
            ComposerEvent::SelectProvider(provider_id) => {
                let Some(chat_id) = self.active_chat_id.clone() else {
                    return;
                };

                let result = self.store.update(cx, |store, cx| {
                    store.switch_chat_provider(&chat_id, provider_id, cx)
                });

                match result {
                    Ok(false) => {}
                    Ok(true) => {
                        let had_auth_state = if let Some(state) = self.chat_states.get_mut(&chat_id)
                        {
                            let had =
                                state.auth_override.take().is_some() || state.reconnecting_auth;

                            state.reconnecting_auth = false;

                            had
                        } else {
                            false
                        };

                        self.prune_chat_state_if_empty(&chat_id);

                        if had_auth_state {
                            self.store.update(cx, |store, cx| {
                                store.update_chat_phase(&chat_id, ChatPhase::Idle, cx);
                            });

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
            ComposerEvent::SetConfigOption { config_id, value } => {
                let Some(chat) = self.last_slice.active_chat.clone() else {
                    return;
                };

                if config_id.eq_ignore_ascii_case("mode")
                    && self.active_chat_effective_phase(&chat, cx).is_working()
                {
                    return;
                }

                let bridge = self.store.read(cx).runtime().clone();

                if !bridge.is_chat_live(&chat.chat_id) && !self.composer.read(cx).is_live_session()
                {
                    let current_options = self.composer.read(cx).session_config_options();

                    let is_thought_change = is_thought_level_option_id(config_id)
                        || current_options.iter().any(|opt| {
                            opt.id.eq_ignore_ascii_case(config_id) && opt.is_thought_level()
                        });

                    if is_thought_change
                        && let Some(active_model) = current_options
                            .iter()
                            .find(|opt| {
                                opt.id.eq_ignore_ascii_case("model")
                                    || opt
                                        .category
                                        .as_deref()
                                        .is_some_and(|cat| cat.eq_ignore_ascii_case("model"))
                            })
                            .map(|opt| opt.current_value.trim().to_string())
                            .filter(|val| !val.is_empty())
                    {
                        bridge.record_manual_thought_level(&chat.provider_id, &active_model, value);
                    }

                    bridge.queue_pending_config_option(
                        &chat.chat_id,
                        config_id.clone(),
                        value.clone(),
                    );

                    self.sync_composer_for_active_chat(cx);

                    return;
                }

                let overlays = self.overlays.downgrade();

                bridge.set_config_option(
                    chat.chat_id,
                    config_id.clone(),
                    value.clone(),
                    cx,
                    move |result, async_cx| {
                        if let Err(err) = result {
                            overlays.toast_err_async(
                                "Failed to update option",
                                Some(SharedString::from(err)),
                                async_cx,
                            );
                        }
                    },
                );
            }
            ComposerEvent::SetMode(mode_id) => {
                let Some(chat) = self.last_slice.active_chat.clone() else {
                    return;
                };

                if self.active_chat_effective_phase(&chat, cx).is_working() {
                    return;
                }

                let bridge = self.store.read(cx).runtime().clone();

                if !bridge.is_chat_live(&chat.chat_id) && !self.composer.read(cx).is_live_session()
                {
                    bridge.queue_pending_mode(&chat.chat_id, mode_id.clone());

                    self.sync_composer_for_active_chat(cx);

                    return;
                }

                let overlays = self.overlays.downgrade();

                bridge.set_mode(
                    chat.chat_id,
                    mode_id.clone(),
                    cx,
                    move |result, async_cx| {
                        if let Err(err) = result {
                            overlays.toast_err_async(
                                "Failed to switch mode",
                                Some(SharedString::from(err)),
                                async_cx,
                            );
                        }
                    },
                );
            }
            ComposerEvent::RemoveQueuedPrompt(item_id) => {
                if let Some(chat_id) = &self.active_chat_id {
                    self.store
                        .read(cx)
                        .runtime()
                        .remove_queued_prompt(chat_id, item_id, cx);
                }
            }
            ComposerEvent::PauseQueue => {
                if let Some(chat_id) = &self.active_chat_id {
                    self.store.read(cx).runtime().pause_queue(chat_id, cx);
                }
            }
            ComposerEvent::ClearQueue => {
                if let Some(chat_id) = &self.active_chat_id {
                    self.store.read(cx).runtime().clear_queue(chat_id, cx);
                }
            }
            ComposerEvent::SetQueuedPromptEditing {
                chat_id,
                item_id,
                editing,
            } => {
                let target_chat_id = chat_id.clone().or_else(|| self.active_chat_id.clone());

                if let Some(target_chat_id) = target_chat_id {
                    let bridge = self.store.read(cx).runtime().clone();
                    let overlays = self.overlays.downgrade();

                    bridge.set_queued_prompt_editing(
                        target_chat_id,
                        item_id.clone(),
                        *editing,
                        cx,
                        move |result, async_cx| {
                            if let Err(err) = result {
                                overlays.toast_err_async(
                                    "Failed to update queued message state",
                                    Some(SharedString::from(err)),
                                    async_cx,
                                );
                            }
                        },
                    );
                }
            }
            ComposerEvent::UpdateQueuedPrompt {
                item_id,
                text,
                attachments,
                references,
            } => {
                if let Some(chat_id) = self.active_chat_id.clone() {
                    let bridge = self.store.read(cx).runtime().clone();
                    let overlays = self.overlays.downgrade();

                    bridge.update_queued_prompt(
                        chat_id,
                        item_id.clone(),
                        text.clone(),
                        attachments.clone(),
                        references.clone(),
                        cx,
                        move |result, async_cx| {
                            if let Err(err) = result {
                                overlays.toast_err_async(
                                    "Failed to save queued message",
                                    Some(SharedString::from(err)),
                                    async_cx,
                                );
                            }
                        },
                    );
                }
            }
            ComposerEvent::MoveQueuedPrompt { item_id, delta } => {
                if let Some(chat_id) = &self.active_chat_id {
                    self.store
                        .read(cx)
                        .runtime()
                        .move_queued_prompt(chat_id, item_id, *delta, cx);
                }
            }
            ComposerEvent::SteerQueuedPrompt(item_id) => {
                let Some(chat_id) = self.active_chat_id.clone() else {
                    return;
                };

                let bridge = self.store.read(cx).runtime().clone();
                let overlays = self.overlays.downgrade();

                bridge.steer_queued_prompt(
                    chat_id,
                    item_id.clone(),
                    cx,
                    move |result, async_cx| {
                        if let Err(err) = result {
                            overlays.toast_err_async(
                                "Failed to send queued message",
                                Some(SharedString::from(err)),
                                async_cx,
                            );
                        }
                    },
                );
            }
            ComposerEvent::ResumeQueue => {
                if let Some(chat_id) = self.active_chat_id.clone() {
                    let bridge = self.store.read(cx).runtime().clone();
                    let overlays = self.overlays.downgrade();

                    bridge.resume_queue(chat_id, cx, move |result, async_cx| {
                        if let Err(err) = result {
                            overlays.toast_err_async(
                                "Failed to resume queue",
                                Some(SharedString::from(err)),
                                async_cx,
                            );
                        }
                    });
                }
            }
            ComposerEvent::RespondPermission {
                request_id,
                decision,
            } => {
                self.dispatch_permission_response(
                    self.active_chat_id.clone(),
                    request_id,
                    decision,
                    true,
                    cx,
                );
            }
            ComposerEvent::RespondQuestion {
                request_id,
                decision,
            } => {
                self.dispatch_question_response(
                    self.active_chat_id.clone(),
                    request_id,
                    decision,
                    true,
                    cx,
                );
            }
            ComposerEvent::RespondUrl {
                request_id,
                decision,
            } => {
                self.dispatch_url_response(
                    self.active_chat_id.clone(),
                    request_id,
                    *decision,
                    true,
                    cx,
                );
            }
            ComposerEvent::ReconnectAuth => {
                self.reconnect_active_chat_after_auth(cx);
            }
            ComposerEvent::OpenProviderSettings(provider_id) => {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.open_provider_settings(provider_id.clone(), cx);
                });
            }
            ComposerEvent::CopyAuthCommand(command) => {
                cx.write_to_clipboard(ClipboardItem::new_string(command.clone()));

                let msg = tr!(cx, "auth_required.command_copied");

                self.overlays
                    .toast_ok(msg, Some(SharedString::from(command.clone())), cx);
            }
            ComposerEvent::CopySnippet(snippet) => {
                cx.write_to_clipboard(ClipboardItem::new_string(snippet.to_string()));

                let msg = tr!(cx, "chat.copied");

                self.overlays.toast_ok(msg, None, cx);
            }
            ComposerEvent::OpenImageLightbox(request) => {
                let request = request.clone();

                self.overlays.update(cx, |overlays, cx| {
                    overlays.open_image_lightbox(request, cx);
                });
            }
            ComposerEvent::OpenSubagent(subagent_id) => {
                if let Some(chat_id) = self.active_chat_id.clone() {
                    self.open_subagent_sheet(chat_id, subagent_id.clone(), cx);
                }
            }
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

                match self
                    .store
                    .update(cx, |store, cx| store.reset_chat(&chat_id, cx))
                {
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

                        self.composer.update(cx, |composer, cx| {
                            composer.clear_draft(window, cx);
                        });

                        let focus_handle = self.composer.read(cx).input_focus_handle(cx);

                        window.focus(&focus_handle, cx);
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

                let task = self
                    .store
                    .update(cx, |store, cx| store.fork_chat(&chat_id, cx));

                let window_handle = window.window_handle();

                cx.spawn(async move |this, cx| match task.await {
                    Ok(_) => {
                        let _ = window_handle.update(cx, |_, window, cx| {
                            let _ = this.update(cx, |this, cx| {
                                this.composer.update(cx, |composer, cx| {
                                    composer.clear_draft(window, cx);
                                });

                                let focus_handle = this.composer.read(cx).input_focus_handle(cx);

                                window.focus(&focus_handle, cx);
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
                let workspace_id = self
                    .last_slice
                    .active_workspace
                    .as_ref()
                    .map(|ws| ws.id.clone())
                    .or_else(|| self.store.read(cx).active_workspace_id().cloned());

                let source_chat_id = self
                    .active_chat_id
                    .clone()
                    .or_else(|| self.store.read(cx).active_chat_id().cloned());

                if let Some(workspace_id) = workspace_id {
                    self.overlays.update(cx, |overlays, cx| {
                        overlays.open_resume_session(workspace_id, source_chat_id, cx);
                    });
                }
            }
            ClientSlashCommand::Import => {
                let workspace_id = self
                    .last_slice
                    .active_workspace
                    .as_ref()
                    .map(|ws| ws.id.clone())
                    .or_else(|| self.store.read(cx).active_workspace_id().cloned());

                self.overlays.update(cx, |overlays, cx| {
                    overlays.open_external_sessions_settings(workspace_id, cx);
                });
            }
            ClientSlashCommand::SideChat { kind, prompt } => {
                let Some(parent_chat_id) = self.active_chat_id.clone() else {
                    return;
                };

                self.composer.update(cx, |composer, cx| {
                    composer.clear_draft(window, cx);
                });

                let trimmed_prompt = prompt.trim().to_string();

                let reusable_side_id = if *kind == SideCommandKind::Side {
                    let panel = self.store.read(cx).right_panel_state(&parent_chat_id);
                    let active_id = panel.active_side_chat_id().cloned();
                    let active_working = self.right_sidebar.read(cx).active_side_chat_working(cx);

                    if trimmed_prompt.is_empty() || !active_working {
                        active_id
                    } else {
                        None
                    }
                } else {
                    None
                };

                if let Some(side_chat_id) = reusable_side_id {
                    self.store.update(cx, |store, cx| {
                        store.set_right_panel_open(&parent_chat_id, true, cx);
                    });

                    self.right_sidebar.update(cx, |panel, cx| {
                        panel.queue_prompt_for_side_chat(side_chat_id, trimmed_prompt, window, cx);
                    });

                    return;
                }

                let task = self.store.update(cx, |store, cx| {
                    store.create_side_chat(&parent_chat_id, None, cx)
                });

                let window_handle = window.window_handle();

                cx.spawn(async move |this, cx| match task.await {
                    Ok(entry) => {
                        let _ = window_handle.update(cx, |_, window, cx| {
                            let _ = this.update(cx, |this, cx| {
                                this.right_sidebar.update(cx, |panel, cx| {
                                    panel.queue_prompt_for_side_chat(
                                        entry.chat_id.clone(),
                                        trimmed_prompt,
                                        window,
                                        cx,
                                    );
                                });
                            });
                        });
                    }
                    Err(err) => {
                        let _ = this.update(cx, |this, cx| {
                            let msg = tr!(cx, "side_chat.create_failed");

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
        }
    }
}
