//! Prompt submission pipeline, workspace trust checks, auth reconnection, and git branch polling.

use std::path::PathBuf;

use gpui::{AppContext, Context, SharedString, Task, WeakEntity, Window};
use nmd_base::id::{ChatId, TranscriptItemId, WorkspaceId};
use nmd_chat_ui::ChatView;
use nmd_i18n::tr;
use nmd_protocol::chat::{BlobRef, ChatPhase, FileReference};
use nmd_protocol::trust::{
    RepoScriptApprovalMode, RepoScriptFileDigest, WorkspaceTrustPrepareResult,
};
use nmd_storage::provider::ProviderConfig;

use super::super::composer_view::ComposerSessionState;
use super::super::settings_helpers::OverlayToastExt;
use super::WorkspaceView;
use super::chat_activity::derive_chat_activity;
use super::trust_modal_host::PendingTrustApproval;
use crate::app_runtime::now_ms;

#[derive(Clone)]
pub(super) struct PendingAuthRetryPrompt {
    pub(super) text: String,
    pub(super) attachments: Vec<BlobRef>,
    pub(super) references: Vec<FileReference>,
    pub(super) steer: bool,
}

pub(super) struct AuthRequiredOverride {
    pub(super) error_message: String,
    pub(super) retry_prompt: Option<PendingAuthRetryPrompt>,
}

pub(super) struct PendingTrustCheck {
    pub(super) generation: u64,
    pub(super) optimistic_entry: Option<(WeakEntity<ChatView>, TranscriptItemId)>,
    pub(super) followups: Vec<PendingAuthRetryPrompt>,
    pub(super) _task: Task<()>,
}

impl WorkspaceView {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn submit_prompt_for_active_chat(
        &mut self,
        expected_chat_id: Option<&ChatId>,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        steer: bool,
        clear_draft_window: Option<&Window>,
        cx: &mut Context<Self>,
    ) {
        let Some(chat) = self.last_slice.active_chat.clone() else {
            return;
        };

        if let Some(expected) = expected_chat_id
            && &chat.chat_id != expected
        {
            return;
        }

        let (bridge, provider) = {
            let store = self.store.read(cx);

            let provider = store
                .provider_by_id(&chat.provider_id)
                .or_else(|| store.default_provider())
                .cloned();

            (store.runtime().clone(), provider)
        };

        let Some(provider) = provider else {
            self.overlays.toast_err("No provider configured", None, cx);

            return;
        };

        // Ensure the chat has an active patch subscription before starting the turn.
        if self
            .cached_views
            .get(&chat.chat_id)
            .is_none_or(|entry| !entry.attached_live)
            && bridge.chat_runtime().is_some()
        {
            self.attach_chat_entry(&chat, cx);
        }

        if let Some(state) = self.chat_states.get_mut(&chat.chat_id) {
            state.auth_override = None;
        }

        self.prune_chat_state_if_empty(&chat.chat_id);

        let is_live = bridge.is_chat_live(&chat.chat_id);
        let effective_phase = self.active_chat_effective_phase(&chat, cx);

        let needs_start_or_reconnect = !is_live || effective_phase == ChatPhase::AuthRequired;
        let is_running = effective_phase.is_working();

        if let Some(pending) = self
            .chat_states
            .get_mut(&chat.chat_id)
            .and_then(|s| s.pending_trust_check.as_mut())
        {
            pending.followups.push(PendingAuthRetryPrompt {
                text,
                attachments,
                references,
                steer,
            });

            if let Some(window) = clear_draft_window {
                self.composer.update(cx, |composer, cx| {
                    composer.clear_draft(window, cx);
                });
            }

            return;
        }

        let status_label = needs_start_or_reconnect.then(|| {
            tr!(
                cx,
                "chat.starting_provider",
                provider = provider.name.as_str()
            )
        });

        let optimistic_entry = if !is_running {
            self.cached_views.get(&chat.chat_id).map(|entry| {
                let pane = entry.pane.clone();

                let optimistic_id = pane.update(cx, |pane, cx| {
                    pane.push_optimistic_user_message_with_extras(
                        text.clone(),
                        attachments.clone(),
                        references.clone(),
                        status_label,
                        cx,
                    )
                });

                (pane.downgrade(), optimistic_id)
            })
        } else {
            None
        };

        if !is_running {
            let optimistic_phase = if needs_start_or_reconnect {
                ChatPhase::Starting
            } else {
                ChatPhase::Prompting
            };

            let chat_id = chat.chat_id.clone();

            self.store.update(cx, |store, cx| {
                store.update_chat_phase(&chat_id, optimistic_phase, cx);
            });

            if let Some(entry) = self.cached_views.get(&chat.chat_id) {
                let (mut slots, plan_docked) = {
                    let pane_ref = entry.pane.read(cx);

                    (pane_ref.slots().clone(), pane_ref.is_plan_docked())
                };

                slots.phase = optimistic_phase;

                let next_state =
                    self.build_composer_session_state(&chat, is_live, &slots, plan_docked, cx);

                self.composer.update(cx, |composer, cx| {
                    composer.sync_session(next_state, cx);
                });
            }
        }

        if let Some(window) = clear_draft_window {
            self.composer.update(cx, |composer, cx| {
                composer.record_submitted_prompt(Some(&chat.chat_id), &text, cx);
                composer.clear_draft(window, cx);
            });
        } else {
            self.composer.update(cx, |composer, cx| {
                composer.record_submitted_prompt(Some(&chat.chat_id), &text, cx);
            });
        }

        if !is_live && let Some(workspace) = self.last_slice.active_workspace.clone() {
            let auto_pre_trust = self.store.read(cx).preferences().auto_pre_trust_workspaces;

            if bridge.should_prepare_workspace_trust(&workspace, &provider, auto_pre_trust) {
                self.next_trust_check_gen = self.next_trust_check_gen.wrapping_add(1);

                let generation = self.next_trust_check_gen;
                let chat_id = chat.chat_id.clone();
                let workspace_id = chat.workspace_id.clone();
                let trust_bridge = bridge.clone();
                let trust_workspace = workspace.clone();
                let trust_provider = provider.clone();
                let optimistic_for_cancel = optimistic_entry.clone();

                let bg_task = cx.background_spawn(async move {
                    trust_bridge
                        .prepare_workspace_trust(&trust_workspace, &trust_provider, auto_pre_trust)
                        .await
                });

                let task_chat_id = chat_id.clone();

                let fg_task = cx.spawn(async move |this, cx| {
                    let prepared = bg_task.await;

                    let _ =
                        this.update(cx, |this, cx| {
                            let is_current = this
                                .chat_states
                                .get(&task_chat_id)
                                .and_then(|s| s.pending_trust_check.as_ref())
                                .is_some_and(|pending| pending.generation == generation);

                            if !is_current {
                                return;
                            }

                            let followups = this
                                .chat_states
                                .get_mut(&task_chat_id)
                                .and_then(|s| s.pending_trust_check.take())
                                .map(|pending| pending.followups)
                                .unwrap_or_default();

                            this.prune_chat_state_if_empty(&task_chat_id);

                            let still_open_and_awake =
                                this.store.read(cx).chats().iter().any(|entry| {
                                    entry.chat_id == task_chat_id && !entry.hibernated
                                });

                            let pane_matches =
                                optimistic_entry.as_ref().is_none_or(|(pane_weak, _)| {
                                    this.cached_views.get(&task_chat_id).is_some_and(|entry| {
                                        pane_weak.upgrade().is_some_and(|pane| pane == entry.pane)
                                    })
                                });

                            if !still_open_and_awake || !pane_matches {
                                if let Some((pane_weak, optimistic_id)) = optimistic_entry {
                                    let _ = pane_weak.update(cx, |pane, cx| {
                                        pane.rollback_optimistic_user_message(&optimistic_id, cx);
                                    });
                                }

                                return;
                            }

                            if let WorkspaceTrustPrepareResult::NeedsApproval {
                                bundle_hash,
                                previously_approved,
                                files,
                                ..
                            } = prepared
                            {
                                this.trust_modal_open = true;

                                this.trust_modal.update(cx, |modal, cx| {
                                    modal.open(
                                        PendingTrustApproval {
                                            workspace,
                                            chat_id: task_chat_id,
                                            workspace_id,
                                            provider,
                                            text,
                                            attachments,
                                            references,
                                            steer,
                                            optimistic_entry,
                                            bundle_hash,
                                            previously_approved,
                                            files,
                                        },
                                        cx,
                                    );
                                });

                                return;
                            }

                            this.dispatch_prompt_submission(
                                task_chat_id.clone(),
                                workspace_id.clone(),
                                provider.clone(),
                                text,
                                attachments,
                                references,
                                steer,
                                optimistic_entry,
                                cx,
                            );

                            for followup in followups {
                                this.dispatch_prompt_submission(
                                    task_chat_id.clone(),
                                    workspace_id.clone(),
                                    provider.clone(),
                                    followup.text,
                                    followup.attachments,
                                    followup.references,
                                    followup.steer,
                                    None,
                                    cx,
                                );
                            }
                        });
                });

                self.chat_state_mut(&chat_id).pending_trust_check = Some(PendingTrustCheck {
                    generation,
                    optimistic_entry: optimistic_for_cancel,
                    followups: Vec::new(),
                    _task: fg_task,
                });

                return;
            }
        }

        self.dispatch_prompt_submission(
            chat.chat_id,
            chat.workspace_id,
            provider,
            text,
            attachments,
            references,
            steer,
            optimistic_entry,
            cx,
        );
    }

    pub(super) fn reconnect_active_chat_after_auth(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = self.last_slice.active_chat.clone() else {
            return;
        };

        if self
            .chat_states
            .get(&chat.chat_id)
            .is_some_and(|s| s.reconnecting_auth)
        {
            return;
        }

        let (bridge, provider) = {
            let store = self.store.read(cx);

            let provider = store
                .provider_by_id(&chat.provider_id)
                .or_else(|| store.default_provider())
                .cloned();

            (store.runtime().clone(), provider)
        };

        let Some(provider) = provider else {
            self.overlays.toast_err("No provider configured", None, cx);

            return;
        };

        if self
            .cached_views
            .get(&chat.chat_id)
            .is_none_or(|entry| !entry.attached_live)
            && bridge.chat_runtime().is_some()
        {
            self.attach_chat_entry(&chat, cx);
        }

        self.chat_state_mut(&chat.chat_id).reconnecting_auth = true;

        self.sync_composer_for_active_chat(cx);

        let has_retry_prompt = self
            .chat_states
            .get(&chat.chat_id)
            .and_then(|s| s.auth_override.as_ref())
            .is_some_and(|override_info| override_info.retry_prompt.is_some());

        let this_weak = cx.weak_entity();
        let target_chat_id = chat.chat_id.clone();
        let target_workspace_id = chat.workspace_id.clone();
        let target_provider = provider.clone();

        self.store.update(cx, |store, _| {
            store.ensure_chat_persisted(&target_chat_id);
        });

        bridge.reconnect_chat_after_auth(
            chat.chat_id,
            chat.workspace_id,
            provider,
            !has_retry_prompt,
            cx,
            move |result, async_cx| {
                let _ = this_weak.update(async_cx, |this, cx| {
                    if let Some(state) = this.chat_states.get_mut(&target_chat_id) {
                        state.reconnecting_auth = false;
                    }

                    match result {
                        Ok(()) => {
                            let pending_retry = this
                                .chat_states
                                .get_mut(&target_chat_id)
                                .and_then(|s| s.auth_override.take())
                                .and_then(|override_info| override_info.retry_prompt);

                            this.prune_chat_state_if_empty(&target_chat_id);

                            this.store.update(cx, |store, cx| {
                                store.update_chat_phase(&target_chat_id, ChatPhase::Ready, cx);
                            });

                            if let Some(retry) = pending_retry {
                                let optimistic_entry =
                                    this.cached_views.get(&target_chat_id).map(|entry| {
                                        let pane = entry.pane.clone();

                                        let optimistic_id = pane.update(cx, |pane, cx| {
                                            pane.push_optimistic_user_message_with_extras(
                                                retry.text.clone(),
                                                retry.attachments.clone(),
                                                retry.references.clone(),
                                                None,
                                                cx,
                                            )
                                        });

                                        (pane.downgrade(), optimistic_id)
                                    });

                                this.dispatch_prompt_submission(
                                    target_chat_id.clone(),
                                    target_workspace_id.clone(),
                                    target_provider.clone(),
                                    retry.text,
                                    retry.attachments,
                                    retry.references,
                                    retry.steer,
                                    optimistic_entry,
                                    cx,
                                );
                            } else {
                                if this.active_chat_id.as_ref() == Some(&target_chat_id) {
                                    this.sync_composer_for_active_chat(cx);
                                }

                                let msg = tr!(cx, "auth_required.reconnected_toast");

                                this.overlays.toast_ok(msg, None, cx);
                            }
                        }
                        Err(err) => {
                            if err.is_auth_required {
                                let state = this.chat_state_mut(&target_chat_id);

                                if let Some(override_info) = state.auth_override.as_mut() {
                                    override_info.error_message = err.message.clone();
                                } else {
                                    state.auth_override = Some(AuthRequiredOverride {
                                        error_message: err.message.clone(),
                                        retry_prompt: None,
                                    });
                                }

                                this.store.update(cx, |store, cx| {
                                    store.update_chat_phase(
                                        &target_chat_id,
                                        ChatPhase::AuthRequired,
                                        cx,
                                    );
                                });
                            } else {
                                if let Some(state) = this.chat_states.get_mut(&target_chat_id) {
                                    state.auth_override = None;
                                }

                                this.prune_chat_state_if_empty(&target_chat_id);

                                this.store.update(cx, |store, cx| {
                                    store.update_chat_phase(&target_chat_id, ChatPhase::Error, cx);
                                });
                            }

                            if this.active_chat_id.as_ref() == Some(&target_chat_id) {
                                this.sync_composer_for_active_chat(cx);
                            }

                            if !err.is_auth_required {
                                let msg = tr!(cx, "auth_required.reconnect_failed");

                                this.overlays.toast_err(
                                    msg,
                                    Some(SharedString::from(err.message)),
                                    cx,
                                );
                            }
                        }
                    }
                });
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch_prompt_submission(
        &mut self,
        chat_id: ChatId,
        workspace_id: WorkspaceId,
        provider: ProviderConfig,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        steer: bool,
        optimistic_entry: Option<(WeakEntity<ChatView>, TranscriptItemId)>,
        cx: &mut Context<Self>,
    ) {
        let bridge = self.store.read(cx).runtime().clone();
        let overlays = self.overlays.downgrade();
        let store_weak = self.store.downgrade();
        let this_weak = cx.weak_entity();
        let chat_id_for_err = chat_id.clone();

        let retry_candidate = PendingAuthRetryPrompt {
            text: text.clone(),
            attachments: attachments.clone(),
            references: references.clone(),
            steer,
        };

        let had_content_before_send = self.store.read(cx).can_archive_chat_id(&chat_id);

        self.store.update(cx, |store, cx| {
            store.ensure_chat_persisted(&chat_id);
            store.clear_external_sync_modified(&chat_id, cx);
            store.sync_chat_updated_at(&chat_id, now_ms(), cx);
        });

        bridge.submit_prompt(
            chat_id,
            workspace_id,
            provider,
            text,
            attachments,
            references,
            steer,
            cx,
            move |result, async_cx| {
                if let Err(err) = result {
                    let mut rolled_back_to_empty = !had_content_before_send;

                    if let Some((pane_weak, optimistic_id)) = optimistic_entry
                        && let Ok(is_empty) = pane_weak.update(async_cx, |pane, cx| {
                            pane.rollback_optimistic_user_message(&optimistic_id, cx);

                            pane.items().is_empty() && pane.latest_activity_at_ms().is_none()
                        })
                    {
                        rolled_back_to_empty &= is_empty;
                    }

                    if err.is_auth_required {
                        let error_message = err.message;

                        let _ = this_weak.update(async_cx, |this, cx| {
                            this.chat_state_mut(&chat_id_for_err).auth_override =
                                Some(AuthRequiredOverride {
                                    error_message,
                                    retry_prompt: Some(retry_candidate),
                                });

                            this.store.update(cx, |store, cx| {
                                if rolled_back_to_empty {
                                    store.clear_chat_last_activity(&chat_id_for_err, cx);
                                }

                                store.update_chat_phase(
                                    &chat_id_for_err,
                                    ChatPhase::AuthRequired,
                                    cx,
                                );
                            });

                            if this.active_chat_id.as_ref() == Some(&chat_id_for_err) {
                                this.sync_composer_for_active_chat(cx);
                            }
                        });
                    } else {
                        let _ = store_weak.update(async_cx, |store, cx| {
                            if rolled_back_to_empty {
                                store.clear_chat_last_activity(&chat_id_for_err, cx);
                            }

                            store.update_chat_phase(&chat_id_for_err, ChatPhase::Error, cx);
                        });

                        overlays.toast_err_async(
                            "Failed to send message",
                            Some(SharedString::from(err.message)),
                            async_cx,
                        );
                    }
                }
            },
        );
    }

    pub(super) fn resolve_workspace_trust(
        &mut self,
        pending: PendingTrustApproval,
        approval: Option<RepoScriptApprovalMode>,
        continue_prompt: bool,
        cx: &mut Context<Self>,
    ) {
        if !continue_prompt {
            if let Some((pane_weak, optimistic_id)) = pending.optimistic_entry {
                let _ = pane_weak.update(cx, |pane, cx| {
                    pane.rollback_optimistic_user_message(&optimistic_id, cx);
                });
            }

            let chat_id = pending.chat_id.clone();

            self.store.update(cx, |store, cx| {
                store.update_chat_phase(&chat_id, ChatPhase::Idle, cx);
            });

            if let Some(entry) = self.cached_views.get(&pending.chat_id) {
                let (slots, plan_docked, latest_preview, changed_files) = {
                    let pane_ref = entry.pane.read(cx);

                    (
                        pane_ref.slots().clone(),
                        pane_ref.is_plan_docked(),
                        pane_ref.latest_assistant_preview(),
                        pane_ref.changed_file_count(),
                    )
                };

                let activity = derive_chat_activity(&slots, latest_preview, changed_files);

                self.store.update(cx, |store, cx| {
                    store.sync_chat_activity(&pending.chat_id, activity, cx);
                });

                let fallback_summary = self
                    .last_slice
                    .active_chat
                    .as_ref()
                    .filter(|chat| chat.chat_id == pending.chat_id)
                    .cloned();

                let next_state = if let Some(summary) = fallback_summary {
                    self.build_composer_session_state(&summary, false, &slots, plan_docked, cx)
                } else {
                    ComposerSessionState::from_slots(
                        Some(pending.workspace.clone()),
                        pending.provider.id.clone(),
                        pending.provider.kind(),
                        false,
                        &slots,
                        plan_docked,
                    )
                    .with_chat_id(pending.chat_id.clone())
                };

                self.composer.update(cx, |composer, cx| {
                    composer.sync_session(next_state, cx);
                });
            }

            return;
        }

        if let Some(mode) = approval {
            let bridge = self.store.read(cx).runtime().clone();
            let auto_pre_trust = self.store.read(cx).preferences().auto_pre_trust_workspaces;

            let digests: Vec<RepoScriptFileDigest> = pending
                .files
                .iter()
                .map(|file| RepoScriptFileDigest {
                    display_path: file.display_path.clone(),
                    sha256: file.sha256.clone(),
                })
                .collect();

            let approve_workspace = pending.workspace.clone();
            let approve_provider = pending.provider.clone();
            let bundle_hash = pending.bundle_hash.clone();

            let bg_task = cx.background_spawn(async move {
                let _ = bridge
                    .approve_workspace_trust(
                        &approve_workspace,
                        &approve_provider,
                        auto_pre_trust,
                        bundle_hash,
                        digests,
                        mode,
                    )
                    .await;
            });

            let chat_id = pending.chat_id.clone();
            let task_chat_id = chat_id.clone();

            let fg_task = cx.spawn(async move |this, cx| {
                bg_task.await;

                let _ = this.update(cx, |this, cx| {
                    if let Some(state) = this.chat_states.get_mut(&task_chat_id) {
                        state.pending_trust_approval = None;
                    }

                    this.prune_chat_state_if_empty(&task_chat_id);

                    this.store.update(cx, |store, cx| {
                        store.refresh_repo_script_trusts(cx);
                    });

                    let still_open_and_awake = this
                        .store
                        .read(cx)
                        .chats()
                        .iter()
                        .any(|entry| entry.chat_id == task_chat_id && !entry.hibernated);

                    if !still_open_and_awake {
                        if let Some((pane_weak, optimistic_id)) = pending.optimistic_entry {
                            let _ = pane_weak.update(cx, |pane, cx| {
                                pane.rollback_optimistic_user_message(&optimistic_id, cx);
                            });
                        }

                        return;
                    }

                    this.dispatch_prompt_submission(
                        pending.chat_id,
                        pending.workspace_id,
                        pending.provider,
                        pending.text,
                        pending.attachments,
                        pending.references,
                        pending.steer,
                        pending.optimistic_entry,
                        cx,
                    );
                });
            });

            self.chat_state_mut(&chat_id).pending_trust_approval = Some(fg_task);

            return;
        }

        self.dispatch_prompt_submission(
            pending.chat_id,
            pending.workspace_id,
            pending.provider,
            pending.text,
            pending.attachments,
            pending.references,
            pending.steer,
            pending.optimistic_entry,
            cx,
        );
    }

    pub(super) fn cancel_pending_trust_check(
        &mut self,
        chat_id: &ChatId,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(pending) = self
            .chat_states
            .get_mut(chat_id)
            .and_then(|s| s.pending_trust_check.take())
        else {
            return false;
        };

        self.prune_chat_state_if_empty(chat_id);

        if let Some((pane_weak, optimistic_id)) = pending.optimistic_entry {
            let _ = pane_weak.update(cx, |pane, cx| {
                pane.rollback_optimistic_user_message(&optimistic_id, cx);
            });
        }

        self.store.update(cx, |store, cx| {
            store.update_chat_phase(chat_id, ChatPhase::Idle, cx);
        });

        if self.active_chat_id.as_ref() == Some(chat_id) {
            self.sync_composer_for_active_chat(cx);
        }

        true
    }

    pub(super) fn fetch_git_branch(&self, cwd: String, cx: &mut Context<Self>) {
        let bridge = self.store.read(cx).runtime().clone();
        let target_cwd = cwd.clone();
        let weak_self = cx.weak_entity();
        let status_bar = self.status_bar.downgrade();

        bridge.read_git_branch(PathBuf::from(cwd), cx, move |branch, async_cx| {
            let matches_active_cwd = weak_self
                .read_with(async_cx, |this, _| {
                    this.last_git_cwd.as_deref() == Some(target_cwd.as_str())
                })
                .unwrap_or(false);

            if !matches_active_cwd {
                return;
            }

            let _ = status_bar.update(async_cx, |bar, cx| {
                bar.set_git_branch(Some(branch), cx);
            });
        });
    }
}
