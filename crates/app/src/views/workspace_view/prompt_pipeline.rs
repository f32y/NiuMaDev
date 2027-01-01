//! Prompt submission pipeline, workspace trust checks, auth reconnection, and git branch polling.

use gpui::{App, Context, SharedString, Task, WeakEntity, Window};
use nmd_app_core::{PromptSubmitPlan, PromptSurface, ToastMessage};
use nmd_base::id::{ChatId, TranscriptItemId, WorkspaceId};
use nmd_chat_ui::ChatView;
use nmd_protocol::chat::{BlobRef, ChatPhase, FileReference};
use nmd_protocol::trust::{
    RepoScriptApprovalMode, RepoScriptFileDigest, WorkspaceTrustPrepareResult,
};
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::WorkspaceConfig;

use crate::app_runtime::{AppRuntime, now_ms};
use crate::app_state::ChatSummary;
use crate::views::app_actions::{
    PendingTrustCheck, PreparedPromptSubmit, PromptPayload, emit_err_toast, emit_ok_toast,
    iter_prompt_batch, prepare_prompt_submit, push_optimistic_user_message,
    submit_prompt_to_runtime,
};
use crate::views::composer_view::ComposerSessionState;
use crate::views::workspace_view::WorkspaceView;
use crate::views::workspace_view::chat_activity::derive_chat_activity;
use crate::views::workspace_view::chat_session_host::{
    require_chat_provider, rollback_optimistic_message, spawn_fetch_git_branch,
    starting_provider_status_label,
};
use crate::views::workspace_view::trust_modal_host::PendingTrustApproval;

pub(super) struct AuthRequiredOverride {
    pub(super) error_message: String,
    pub(super) retry_prompt: Option<PromptPayload>,
}

impl WorkspaceView {
    pub(super) fn is_chat_open_and_awake(&self, chat_id: &ChatId, cx: &App) -> bool {
        self.store
            .read(cx)
            .chats()
            .iter()
            .any(|entry| &entry.chat_id == chat_id && !entry.hibernated)
    }

    pub(super) fn sync_composer_if_active(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        if self.active_chat_id.as_ref() == Some(chat_id) {
            self.sync_composer_for_active_chat(cx);
        }
    }

    pub(super) fn ensure_chat_stream_attached(
        &mut self,
        chat: &ChatSummary,
        bridge: &AppRuntime,
        cx: &mut Context<Self>,
    ) {
        if self
            .cached_views
            .get(&chat.chat_id)
            .is_none_or(|entry| !entry.stream.is_live())
            && bridge.chat_runtime().is_some()
        {
            self.attach_chat_entry(chat, cx);
        }
    }

    fn push_optimistic_message(
        &self,
        chat_id: &ChatId,
        payload: &PromptPayload,
        status_label: Option<SharedString>,
        cx: &mut App,
    ) -> Option<(WeakEntity<ChatView>, TranscriptItemId)> {
        let pane = self.cached_views.get(chat_id)?.pane.clone();

        Some(push_optimistic_user_message(
            &pane,
            payload,
            status_label,
            cx,
        ))
    }

    pub(super) fn set_auth_required(
        &mut self,
        chat_id: &ChatId,
        error_message: String,
        retry_prompt: Option<PromptPayload>,
        preserve_existing_retry: bool,
        clear_activity: bool,
        cx: &mut Context<Self>,
    ) {
        let state = self.chat_state_mut(chat_id);

        let next_retry = if preserve_existing_retry {
            state
                .auth_override
                .as_ref()
                .and_then(|e| e.retry_prompt.clone())
                .or(retry_prompt)
        } else {
            retry_prompt
        };

        state.auth_override = Some(AuthRequiredOverride {
            error_message,
            retry_prompt: next_retry,
        });

        self.store.update(cx, |store, cx| {
            if clear_activity {
                store.clear_chat_last_activity(chat_id, cx);
            }
            store.update_chat_phase(chat_id, ChatPhase::AuthRequired, cx);
        });

        self.sync_composer_if_active(chat_id, cx);
    }

    /// Synchronizes `WorkspaceView` with `AppState` if needed and dispatches an initial prompt
    /// for a newly created chat (used when handing off from `NewChatView`).
    pub(crate) fn submit_prompt_for_newly_created_chat(
        &mut self,
        chat_id: &ChatId,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.clone();
        self.handle_store_update(store, cx);
        self.sync_composer_for_active_chat(cx);

        self.submit_prompt_for_active_chat(
            Some(chat_id),
            text,
            attachments,
            references,
            false,
            None,
            cx,
        );

        self.schedule_focus_composer_on_interaction(cx);
    }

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
        if let Some((host_id, chat_id)) = self.active_remote_chat_key() {
            if expected_chat_id.is_some_and(|expected| &chat_id != expected) {
                return;
            }

            self.submit_remote_prompt(
                host_id,
                chat_id,
                text,
                attachments,
                references,
                steer,
                clear_draft_window,
                cx,
            );

            return;
        }

        let Some(chat) = self.last_slice.active_chat.clone() else {
            return;
        };
        if expected_chat_id.is_some_and(|expected| &chat.chat_id != expected) {
            return;
        }
        let Some((bridge, provider)) =
            require_chat_provider(&self.store, &self.overlays, &chat.provider_id, cx)
        else {
            return;
        };

        self.ensure_chat_stream_attached(&chat, &bridge, cx);
        self.update_chat_state(&chat.chat_id, |s| s.auth_override = None);

        let payload = PromptPayload {
            text,
            attachments,
            references,
            steer,
        };

        let has_pending_trust = self
            .chat_states
            .get(&chat.chat_id)
            .is_some_and(|s| s.pending_trust_check.is_some());

        let PreparedPromptSubmit {
            is_live,
            plan,
            trust_task,
        } = prepare_prompt_submit(
            &self.store,
            &bridge,
            PromptSurface::MainChat,
            &chat.chat_id,
            &chat.workspace_id,
            &provider,
            self.active_chat_effective_phase(&chat, cx),
            has_pending_trust,
            cx,
        );

        let (start_phase, push_optimistic, show_starting_label, run_workspace_trust_check) =
            match plan {
                PromptSubmitPlan::QueueBehindPendingTrustCheck => {
                    if let Some(pending) = self
                        .chat_states
                        .get_mut(&chat.chat_id)
                        .and_then(|s| s.pending_trust_check.as_mut())
                    {
                        pending.followups.push(payload);
                    }

                    if let Some(window) = clear_draft_window {
                        self.composer.update(cx, |c, cx| c.clear_draft(window, cx));
                    }

                    return;
                }
                PromptSubmitPlan::Proceed {
                    start_phase,
                    push_optimistic,
                    show_starting_label,
                    run_workspace_trust_check,
                } => (
                    start_phase,
                    push_optimistic,
                    show_starting_label,
                    run_workspace_trust_check,
                ),
            };

        let status_label = starting_provider_status_label(show_starting_label, &provider, cx);
        let optimistic_entry = push_optimistic
            .then(|| self.push_optimistic_message(&chat.chat_id, &payload, status_label, cx))
            .flatten();

        if let Some(next_start) = start_phase {
            let phase = next_start.to_chat_phase();
            self.set_chat_phase(&chat.chat_id, phase, cx);

            if let Some(entry) = self.cached_views.get(&chat.chat_id) {
                let (mut slots, plan_docked) = {
                    let p = entry.pane.read(cx);
                    (p.slots().clone(), p.is_plan_docked())
                };
                slots.phase = phase;
                self.sync_composer_from_slots(&chat, is_live, &slots, plan_docked, cx);
            }
        }

        self.composer.update(cx, |c, cx| {
            c.record_submitted_prompt(Some(&chat.chat_id), &payload.text, cx);
            if let Some(window) = clear_draft_window {
                c.clear_draft(window, cx);
            }
        });

        if run_workspace_trust_check
            && let Some(workspace) = self.last_slice.active_workspace.clone()
            && let Some(bg_task) = trust_task
        {
            self.start_trust_check_for_prompt(
                chat,
                workspace,
                provider,
                bg_task,
                payload,
                optimistic_entry,
                cx,
            );

            return;
        }

        self.dispatch_prompt_submission(
            chat.chat_id,
            chat.workspace_id,
            provider,
            payload,
            optimistic_entry,
            cx,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn start_trust_check_for_prompt(
        &mut self,
        chat: ChatSummary,
        workspace: WorkspaceConfig,
        provider: ProviderConfig,
        bg_task: Task<WorkspaceTrustPrepareResult>,
        payload: PromptPayload,
        optimistic_entry: Option<(WeakEntity<ChatView>, TranscriptItemId)>,
        cx: &mut Context<Self>,
    ) {
        self.next_trust_check_gen = self.next_trust_check_gen.wrapping_add(1);
        let generation = self.next_trust_check_gen;
        let (chat_id, workspace_id) = (chat.chat_id, chat.workspace_id);
        let optimistic_for_cancel = optimistic_entry.clone();
        let task_chat_id = chat_id.clone();

        let fg_task = cx.spawn(async move |this, cx| {
            let prepared = bg_task.await;

            let _ = this.update(cx, |this, cx| {
                let is_current = this
                    .chat_states
                    .get(&task_chat_id)
                    .and_then(|s| s.pending_trust_check.as_ref())
                    .is_some_and(|p| p.generation == generation);

                if !is_current {
                    return;
                }

                let followups = this
                    .chat_states
                    .get_mut(&task_chat_id)
                    .and_then(|s| s.pending_trust_check.take())
                    .map_or_else(Vec::new, |p| p.followups);

                this.prune_chat_state_if_empty(&task_chat_id);

                let pane_matches = optimistic_entry.as_ref().is_none_or(|(weak, _)| {
                    this.cached_views
                        .get(&task_chat_id)
                        .is_some_and(|e| weak.upgrade().is_some_and(|pane| pane == e.pane))
                });

                if !this.is_chat_open_and_awake(&task_chat_id, cx) || !pane_matches {
                    rollback_optimistic_message(optimistic_entry.as_ref(), cx);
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
                                surface: PromptSurface::MainChat,
                                workspace,
                                chat_id: task_chat_id,
                                workspace_id,
                                provider,
                                payload,
                                followups,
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

                for (next_payload, opt) in iter_prompt_batch(payload, optimistic_entry, followups) {
                    this.dispatch_prompt_submission(
                        task_chat_id.clone(),
                        workspace_id.clone(),
                        provider.clone(),
                        next_payload,
                        opt,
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
        let Some((bridge, provider)) =
            require_chat_provider(&self.store, &self.overlays, &chat.provider_id, cx)
        else {
            return;
        };

        self.ensure_chat_stream_attached(&chat, &bridge, cx);
        self.chat_state_mut(&chat.chat_id).reconnecting_auth = true;
        self.sync_composer_for_active_chat(cx);

        let has_retry = self
            .chat_states
            .get(&chat.chat_id)
            .and_then(|s| s.auth_override.as_ref())
            .is_some_and(|info| info.retry_prompt.is_some());

        let this_weak = cx.weak_entity();

        let (target_chat_id, target_ws_id, target_provider) = (
            chat.chat_id.clone(),
            chat.workspace_id.clone(),
            provider.clone(),
        );
        self.store
            .update(cx, |s, _| s.ensure_chat_persisted(&target_chat_id));

        bridge.reconnect_chat_after_auth(
            chat.chat_id,
            chat.workspace_id,
            provider,
            !has_retry,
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
                                .and_then(|info| info.retry_prompt);

                            this.prune_chat_state_if_empty(&target_chat_id);
                            this.set_chat_phase(&target_chat_id, ChatPhase::Ready, cx);

                            if let Some(retry) = pending_retry {
                                let opt =
                                    this.push_optimistic_message(&target_chat_id, &retry, None, cx);

                                this.dispatch_prompt_submission(
                                    target_chat_id.clone(),
                                    target_ws_id.clone(),
                                    target_provider.clone(),
                                    retry,
                                    opt,
                                    cx,
                                );
                            } else {
                                this.sync_composer_if_active(&target_chat_id, cx);
                                emit_ok_toast(&this.overlays, ToastMessage::AuthReconnected, cx);
                            }
                        }
                        Err(err) if err.is_auth_required => {
                            this.set_auth_required(
                                &target_chat_id,
                                err.message,
                                None,
                                true,
                                false,
                                cx,
                            );
                        }
                        Err(err) => {
                            this.update_chat_state(&target_chat_id, |s| s.auth_override = None);
                            this.set_chat_phase(&target_chat_id, ChatPhase::Error, cx);
                            this.sync_composer_if_active(&target_chat_id, cx);

                            emit_err_toast(
                                &this.overlays,
                                ToastMessage::AuthReconnectFailed,
                                err.message,
                                cx,
                            );
                        }
                    }
                });
            },
        );
    }

    pub(super) fn dispatch_prompt_submission(
        &mut self,
        chat_id: ChatId,
        workspace_id: WorkspaceId,
        provider: ProviderConfig,
        payload: PromptPayload,
        optimistic_entry: Option<(WeakEntity<ChatView>, TranscriptItemId)>,
        cx: &mut Context<Self>,
    ) {
        let (store_weak, this_weak) = (self.store.downgrade(), cx.weak_entity());
        let chat_id_for_err = chat_id.clone();
        let retry_candidate = payload.clone();
        let had_content = self.store.read(cx).can_archive_chat_id(&chat_id);

        self.store.update(cx, |s, cx| {
            s.ensure_chat_persisted(&chat_id);
            s.clear_external_sync_modified(&chat_id, cx);
            s.sync_chat_updated_at(&chat_id, now_ms(), cx);
        });

        submit_prompt_to_runtime(
            &self.store,
            &self.overlays,
            PromptSurface::MainChat,
            chat_id,
            workspace_id,
            provider,
            payload,
            optimistic_entry,
            had_content,
            cx,
            move |rollback, err_message, async_cx| {
                if rollback.next_phase == ChatPhase::AuthRequired {
                    let _ = this_weak.update(async_cx, |this, cx| {
                        this.set_auth_required(
                            &chat_id_for_err,
                            err_message,
                            rollback.retain_retry_prompt.then_some(retry_candidate),
                            false,
                            rollback.clear_last_activity,
                            cx,
                        );
                    });
                } else {
                    let clear_last_activity = rollback.clear_last_activity;
                    let next_phase = rollback.next_phase;

                    let _ = store_weak.update(async_cx, |s, cx| {
                        if clear_last_activity {
                            s.clear_chat_last_activity(&chat_id_for_err, cx);
                        }
                        s.update_chat_phase(&chat_id_for_err, next_phase, cx);
                    });
                }
            },
        );
    }

    fn dispatch_pending_trust(&mut self, pending: PendingTrustApproval, cx: &mut Context<Self>) {
        if pending.surface == PromptSurface::SideChat {
            self.right_sidebar.update(cx, |p, cx| {
                p.complete_trust_prompt(
                    &pending.chat_id,
                    pending.provider,
                    pending.payload,
                    pending.optimistic_entry,
                    pending.followups,
                    cx,
                );
            });

            return;
        }

        for (next_payload, opt) in
            iter_prompt_batch(pending.payload, pending.optimistic_entry, pending.followups)
        {
            self.dispatch_prompt_submission(
                pending.chat_id.clone(),
                pending.workspace_id.clone(),
                pending.provider.clone(),
                next_payload,
                opt,
                cx,
            );
        }
    }

    pub(super) fn resolve_workspace_trust(
        &mut self,
        pending: PendingTrustApproval,
        approval: Option<RepoScriptApprovalMode>,
        continue_prompt: bool,
        cx: &mut Context<Self>,
    ) {
        if !continue_prompt {
            if pending.surface == PromptSurface::SideChat {
                self.right_sidebar.update(cx, |p, cx| {
                    p.cancel_trust_prompt(&pending.chat_id, pending.optimistic_entry, cx)
                });
                return;
            }

            rollback_optimistic_message(pending.optimistic_entry.as_ref(), cx);
            self.set_chat_phase(&pending.chat_id, ChatPhase::Idle, cx);

            if let Some(entry) = self.cached_views.get(&pending.chat_id) {
                let (slots, plan_docked, latest_preview, changed_files) = {
                    let p = entry.pane.read(cx);

                    (
                        p.slots().clone(),
                        p.is_plan_docked(),
                        p.latest_assistant_preview(),
                        p.changed_file_count(),
                    )
                };

                let activity = derive_chat_activity(&slots, latest_preview, changed_files);
                self.store.update(cx, |s, cx| {
                    s.sync_chat_activity(&pending.chat_id, activity, cx)
                });

                let provider_ty = pending.provider.ty();

                let next_state = match self
                    .last_slice
                    .active_chat
                    .as_ref()
                    .filter(|c| c.chat_id == pending.chat_id)
                {
                    Some(summary) => {
                        self.build_composer_session_state(summary, false, &slots, plan_docked, cx)
                    }
                    None => ComposerSessionState::from_slots(
                        Some(pending.workspace),
                        pending.provider.id,
                        provider_ty,
                        false,
                        &slots,
                        plan_docked,
                    )
                    .with_chat_id(pending.chat_id),
                };

                self.composer
                    .update(cx, |c, cx| c.sync_session(next_state, cx));
            }

            return;
        }

        let Some(mode) = approval else {
            self.dispatch_pending_trust(pending, cx);
            return;
        };

        let (bridge, auto_pre_trust) = {
            let s = self.store.read(cx);
            (
                s.runtime().clone(),
                s.preferences().auto_pre_trust_workspaces,
            )
        };

        let digests = pending
            .files
            .iter()
            .map(|f| RepoScriptFileDigest {
                display_path: f.display_path.clone(),
                sha256: f.sha256.clone(),
            })
            .collect();

        let bg_task = bridge.approve_workspace_trust(
            pending.workspace.clone(),
            pending.provider.clone(),
            auto_pre_trust,
            pending.bundle_hash.clone(),
            digests,
            mode,
            cx.background_executor(),
        );

        let chat_id = pending.chat_id.clone();
        let task_chat_id = chat_id.clone();

        let fg_task = cx.spawn(async move |this, cx| {
            bg_task.await;

            let _ = this.update(cx, |this, cx| {
                this.update_chat_state(&task_chat_id, |s| s.pending_trust_approval = None);
                this.store
                    .update(cx, |s, cx| s.refresh_repo_script_trusts(cx));

                if pending.surface == PromptSurface::MainChat
                    && !this.is_chat_open_and_awake(&task_chat_id, cx)
                {
                    rollback_optimistic_message(pending.optimistic_entry.as_ref(), cx);
                    return;
                }

                this.dispatch_pending_trust(pending, cx);
            });
        });

        self.chat_state_mut(&chat_id).pending_trust_approval = Some(fg_task);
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
        rollback_optimistic_message(pending.optimistic_entry.as_ref(), cx);
        self.set_chat_phase(chat_id, ChatPhase::Idle, cx);
        self.sync_composer_if_active(chat_id, cx);

        true
    }

    pub(super) fn fetch_git_branch(&self, cwd: String, cx: &mut Context<Self>) {
        let target_cwd = cwd.clone();
        let weak_self = cx.weak_entity();
        let status_bar = self.status_bar.downgrade();

        spawn_fetch_git_branch(&self.store, cwd, cx, move |branch, async_cx| {
            let matches = weak_self
                .read_with(async_cx, |this, _| {
                    this.last_git_cwd.as_deref() == Some(target_cwd.as_str())
                })
                .unwrap_or(false);

            if matches {
                let _ = status_bar.update(async_cx, |bar, cx| bar.set_git_branch(Some(branch), cx));
            }
        });
    }
}
