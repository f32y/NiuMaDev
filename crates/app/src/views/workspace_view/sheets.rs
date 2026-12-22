//! Subagent and background task inspector sheet orchestration and prompt responses.

use std::rc::Rc;

use gpui::{App, AppContext, ClipboardItem, Context, Entity, Focusable, SharedString};
use nmd_base::id::{BackgroundTaskId, ChatId, SubagentId};
use nmd_chat_ui::{
    BackgroundTaskOutputLoader, BackgroundTaskSheet, BackgroundTaskSheetEvent, ChatViewEvent,
};
use nmd_i18n::tr;
use nmd_protocol::chat::{
    BackgroundTask, PermissionDecision, QuestionDecision, SubagentStopOutcome, TranscriptItem,
    UrlDecision,
};
use nmd_protocol::state::ChatWidthPreference;
use nmd_ui::ToastTone;

use super::super::composer_view::ComposerView;
use super::super::settings_helpers::OverlayToastExt;
use super::super::subagent_sheet::{SubagentSheet, SubagentSheetEvent, SubagentSheetInit};
use super::WorkspaceView;
use crate::utils::fetch_background_task_output_into_pane;

pub(super) enum PromptResponseOutcome {
    Submitted,
    NoActiveChat,
    Failed(String),
}

impl WorkspaceView {
    pub(super) fn open_subagent_sheet(
        &mut self,
        chat_id: ChatId,
        subagent_id: SubagentId,
        cx: &mut Context<Self>,
    ) {
        self.background_task_sheet = None;

        self.chat_state_mut(&chat_id).open_subagent_id = Some(subagent_id.clone());

        if let Some((existing_chat_id, sheet, _)) = &self.subagent_sheet
            && existing_chat_id == &chat_id
        {
            let sheet = sheet.clone();

            sheet.update(cx, |sheet, cx| {
                sheet.switch_subagent(subagent_id, cx);
            });

            self.schedule_focus_subagent_sheet(&sheet, cx);

            cx.notify();

            return;
        }

        let (all_subagents, pending_permissions, pending_questions, pending_url_elicitations) =
            if let Some(entry) = self.cached_views.get(&chat_id) {
                let slots = entry.pane.read(cx).slots();

                (
                    slots.subagents.clone().unwrap_or_default(),
                    slots.pending_permissions.clone(),
                    slots.pending_questions.clone().unwrap_or_default(),
                    slots.pending_url_elicitations.clone().unwrap_or_default(),
                )
            } else {
                (Vec::new(), Vec::new(), Vec::new(), Vec::new())
            };

        let workspace_name = self
            .last_slice
            .active_workspace
            .as_ref()
            .map(|ws| SharedString::from(ws.name.clone()))
            .unwrap_or_else(|| SharedString::from("Workspace"));

        let workspace_root = self
            .last_slice
            .active_workspace
            .as_ref()
            .map(|ws| SharedString::from(ws.root_path.clone()));

        let bridge = self.store.read(cx).runtime().clone();
        let image_loader = Some(bridge.image_byte_loader(cx));
        let html_loader = Some(bridge.html_document_loader());
        let chat_width = self.last_slice.chat_width;
        let frame_rate_limit = self.last_slice.frame_rate_limit;
        let auto_load_external_images = self.last_slice.auto_load_external_images;
        let window_visible = self.window_visible;
        let sheet_chat_id = chat_id.clone();

        let sheet = cx.new(|cx| {
            SubagentSheet::new(
                SubagentSheetInit {
                    bridge,
                    chat_id: sheet_chat_id.clone(),
                    subagent_id,
                    workspace_name,
                    workspace_root,
                    image_loader,
                    html_loader,
                    chat_width,
                    frame_rate_limit,
                    auto_load_external_images,
                    window_visible,
                    all_subagents,
                    pending_permissions,
                    pending_questions,
                    pending_url_elicitations,
                },
                cx,
            )
        });

        let event_chat_id = chat_id.clone();

        let sub = cx.subscribe(&sheet, move |this, _sheet, event, cx| {
            this.handle_subagent_sheet_event(event_chat_id.clone(), event, cx);
        });

        self.schedule_focus_subagent_sheet(&sheet, cx);

        self.subagent_sheet = Some((chat_id, sheet, sub));

        cx.notify();
    }

    pub(super) fn close_subagent_sheet(
        &mut self,
        forget_for_chat: bool,
        restore_composer_focus: bool,
        cx: &mut Context<Self>,
    ) {
        let Some((chat_id, _, _)) = self.subagent_sheet.take() else {
            return;
        };

        if forget_for_chat {
            if let Some(state) = self.chat_states.get_mut(&chat_id) {
                state.open_subagent_id = None;
            }

            self.prune_chat_state_if_empty(&chat_id);
        }

        if restore_composer_focus {
            self.schedule_focus_composer(cx);
        }

        cx.notify();
    }

    pub(super) fn sync_subagent_sheet_for_active_chat(
        &mut self,
        chat_id: &ChatId,
        chat_width: ChatWidthPreference,
        cx: &mut Context<Self>,
    ) {
        if let Some((sheet_chat_id, _, _)) = &self.background_task_sheet
            && sheet_chat_id != chat_id
        {
            self.background_task_sheet = None;
        }

        if self
            .subagent_sheet
            .as_ref()
            .is_some_and(|(open_chat_id, _, _)| open_chat_id != chat_id)
        {
            self.subagent_sheet = None;
        }

        if let Some((_, sheet, _)) = &self.subagent_sheet {
            let sheet = sheet.clone();
            let auto_load_external_images = self.last_slice.auto_load_external_images;

            sheet.update(cx, |sheet, cx| {
                sheet.set_chat_width(chat_width, cx);
                sheet.set_auto_load_external_images(auto_load_external_images, cx);
            });
        } else if let Some(saved_subagent_id) = self
            .chat_states
            .get(chat_id)
            .and_then(|s| s.open_subagent_id.clone())
        {
            self.open_subagent_sheet(chat_id.clone(), saved_subagent_id, cx);
        }
    }

    pub(super) fn schedule_focus_subagent_sheet(
        &self,
        sheet: &Entity<SubagentSheet>,
        cx: &mut Context<Self>,
    ) {
        let focus_handle = sheet.focus_handle(cx);
        let window_handle = self.window_handle;

        cx.defer(move |cx| {
            let _ = window_handle.update(cx, |_root, window, cx| {
                window.focus(&focus_handle, cx);
            });
        });
    }

    pub(super) fn stop_subagent_for_chat(
        &mut self,
        chat_id: ChatId,
        subagent_id: SubagentId,
        cx: &mut Context<Self>,
    ) {
        let bridge = self.store.read(cx).runtime().clone();
        let weak = cx.weak_entity();
        let target_chat_id = chat_id.clone();

        bridge.stop_subagent(chat_id, subagent_id, cx, move |outcome, async_cx| {
            let _ = weak.update(async_cx, |this, cx| {
                if let Some((sheet_chat_id, sheet, _)) = &this.subagent_sheet
                    && sheet_chat_id == &target_chat_id
                {
                    let sheet = sheet.clone();

                    sheet.update(cx, |sheet, cx| {
                        sheet.mark_stop_finished(cx);
                    });
                }

                this.toast_stop_outcome(
                    outcome,
                    ToastTone::Info,
                    tr!(cx, "subagent.stopped_toast"),
                    tr!(cx, "subagent.stop_unsupported_toast"),
                    tr!(cx, "subagent.stop_failed_toast"),
                    cx,
                );
            });
        });
    }

    pub(super) fn dispatch_permission_response(
        &self,
        chat_id: Option<ChatId>,
        request_id: &str,
        decision: &PermissionDecision,
        from_composer: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = chat_id else {
            self.finish_prompt_response(
                PromptResponseOutcome::NoActiveChat,
                "Failed to submit approval",
                from_composer,
                |composer, cx| composer.clear_permission_submitting(request_id, cx),
                |sheet, cx| sheet.clear_permission_submitting(request_id, cx),
                cx,
            );

            return;
        };

        let bridge = self.store.read(cx).runtime().clone();
        let req_id = request_id.to_string();
        let weak_self = cx.weak_entity();

        bridge.respond_permission(
            id,
            req_id.clone(),
            decision.clone(),
            cx,
            move |result, async_cx| {
                let outcome = match result {
                    Ok(()) => PromptResponseOutcome::Submitted,
                    Err(err) => PromptResponseOutcome::Failed(err),
                };

                let _ = weak_self.update(async_cx, |this, cx| {
                    this.finish_prompt_response(
                        outcome,
                        "Failed to submit approval",
                        from_composer,
                        |composer, cx| composer.clear_permission_submitting(&req_id, cx),
                        |sheet, cx| sheet.clear_permission_submitting(&req_id, cx),
                        cx,
                    );
                });
            },
        );
    }

    pub(super) fn dispatch_question_response(
        &self,
        chat_id: Option<ChatId>,
        request_id: &str,
        decision: &QuestionDecision,
        from_composer: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = chat_id else {
            self.finish_prompt_response(
                PromptResponseOutcome::NoActiveChat,
                "Failed to submit response",
                from_composer,
                |composer, cx| composer.clear_question_submitting(request_id, cx),
                |sheet, cx| sheet.clear_question_submitting(request_id, cx),
                cx,
            );

            return;
        };

        let bridge = self.store.read(cx).runtime().clone();
        let req_id = request_id.to_string();
        let weak_self = cx.weak_entity();

        bridge.respond_question(
            id,
            req_id.clone(),
            decision.clone(),
            cx,
            move |result, async_cx| {
                let outcome = match result {
                    Ok(()) => PromptResponseOutcome::Submitted,
                    Err(err) => PromptResponseOutcome::Failed(err),
                };

                let _ = weak_self.update(async_cx, |this, cx| {
                    this.finish_prompt_response(
                        outcome,
                        "Failed to submit response",
                        from_composer,
                        |composer, cx| composer.clear_question_submitting(&req_id, cx),
                        |sheet, cx| sheet.clear_question_submitting(&req_id, cx),
                        cx,
                    );
                });
            },
        );
    }

    pub(super) fn dispatch_url_response(
        &self,
        chat_id: Option<ChatId>,
        request_id: &str,
        decision: UrlDecision,
        from_composer: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = chat_id else {
            self.finish_prompt_response(
                PromptResponseOutcome::NoActiveChat,
                "Failed to respond to link request",
                from_composer,
                |composer, cx| composer.clear_url_submitting(request_id, cx),
                |sheet, cx| sheet.clear_url_submitting(request_id, cx),
                cx,
            );

            return;
        };

        let bridge = self.store.read(cx).runtime().clone();
        let req_id = request_id.to_string();
        let weak_self = cx.weak_entity();

        bridge.respond_url(id, req_id.clone(), decision, cx, move |result, async_cx| {
            let outcome = match result {
                Ok(()) => PromptResponseOutcome::Submitted,
                Err(err) => PromptResponseOutcome::Failed(err),
            };

            let _ = weak_self.update(async_cx, |this, cx| {
                this.finish_prompt_response(
                    outcome,
                    "Failed to respond to link request",
                    from_composer,
                    |composer, cx| composer.clear_url_submitting(&req_id, cx),
                    |sheet, cx| sheet.clear_url_submitting(&req_id, cx),
                    cx,
                );
            });
        });
    }

    pub(super) fn finish_prompt_response(
        &self,
        outcome: PromptResponseOutcome,
        err_title: &'static str,
        from_composer: bool,
        clear_composer: impl FnOnce(&mut ComposerView, &mut Context<ComposerView>),
        clear_sheet: impl FnOnce(&mut SubagentSheet, &mut Context<SubagentSheet>),
        cx: &mut Context<Self>,
    ) {
        if matches!(outcome, PromptResponseOutcome::Submitted) {
            return;
        }

        if from_composer {
            self.composer.update(cx, clear_composer);
        } else if let Some((_, sheet, _)) = &self.subagent_sheet {
            sheet.clone().update(cx, clear_sheet);
        }

        if let PromptResponseOutcome::Failed(err) = outcome {
            self.overlays
                .toast_err(err_title, Some(SharedString::from(err)), cx);
        }
    }

    pub(super) fn handle_subagent_sheet_event(
        &mut self,
        chat_id: ChatId,
        event: &SubagentSheetEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            SubagentSheetEvent::Close => {
                self.close_subagent_sheet(true, true, cx);
            }
            SubagentSheetEvent::FocusSheet => {
                if let Some((_, sheet, _)) = &self.subagent_sheet {
                    let sheet = sheet.clone();

                    self.schedule_focus_subagent_sheet(&sheet, cx);
                }
            }
            SubagentSheetEvent::SubagentChanged(next_id) => {
                self.chat_state_mut(&chat_id).open_subagent_id = Some(next_id.clone());
            }
            SubagentSheetEvent::SubagentRebound {
                from_subagent_id,
                to_subagent_id,
            } => {
                if let Some(state) = self.chat_states.get_mut(&chat_id)
                    && state.open_subagent_id.as_ref() == Some(from_subagent_id)
                {
                    state.open_subagent_id = Some(to_subagent_id.clone());
                }
            }
            SubagentSheetEvent::StopSubagent(subagent_id) => {
                self.stop_subagent_for_chat(chat_id, subagent_id.clone(), cx);
            }
            SubagentSheetEvent::OpenBackgroundTask(task_id) => {
                self.open_background_task_sheet(chat_id, task_id.clone(), cx);
            }
            SubagentSheetEvent::StopBackgroundTask(task_id) => {
                self.stop_background_task_for_chat(chat_id, task_id.clone(), cx);
            }
            SubagentSheetEvent::ChatEvent(chat_event) => {
                if matches!(
                    chat_event.as_ref(),
                    ChatViewEvent::QuoteSelection(_)
                        | ChatViewEvent::AskInSideChat(_)
                        | ChatViewEvent::SendToTerminal(_)
                ) {
                    self.close_subagent_sheet(true, false, cx);
                }

                self.handle_chat_view_event(chat_event, cx);
            }
            SubagentSheetEvent::RespondPermission {
                request_id,
                decision,
            } => {
                self.dispatch_permission_response(Some(chat_id), request_id, decision, false, cx);
            }
            SubagentSheetEvent::RespondQuestion {
                request_id,
                decision,
            } => {
                self.dispatch_question_response(Some(chat_id), request_id, decision, false, cx);
            }
            SubagentSheetEvent::RespondUrl {
                request_id,
                decision,
            } => {
                self.dispatch_url_response(Some(chat_id), request_id, *decision, false, cx);
            }
        }
    }

    pub(super) fn resolve_background_task_for_chat(
        &self,
        chat_id: &ChatId,
        task_id: &BackgroundTaskId,
        cx: &App,
    ) -> Option<BackgroundTask> {
        if let Some(entry) = self.cached_views.get(chat_id) {
            let pane = entry.pane.read(cx);

            if let Some(task) = pane
                .slots()
                .background_tasks
                .as_deref()
                .and_then(|list| list.iter().find(|t| t.task_id == *task_id).cloned())
            {
                return Some(task);
            }

            if let Some(task) = pane.items().iter().rev().find_map(|item| match item {
                TranscriptItem::BackgroundTask(bt) if bt.task_id == *task_id => {
                    Some(bt.to_background_task())
                }
                _ => None,
            }) {
                return Some(task);
            }
        }

        if let Some((sheet_chat_id, sheet, _)) = &self.subagent_sheet
            && sheet_chat_id == chat_id
        {
            let sub_pane = sheet.read(cx).chat_view().read(cx);

            if let Some(task) = sub_pane.items().iter().rev().find_map(|item| match item {
                TranscriptItem::BackgroundTask(bt) if bt.task_id == *task_id => {
                    Some(bt.to_background_task())
                }
                _ => None,
            }) {
                return Some(task);
            }
        }

        None
    }

    pub(super) fn load_inline_background_task_output(
        &mut self,
        chat_id: ChatId,
        task_id: BackgroundTaskId,
        cx: &mut Context<Self>,
    ) {
        let Some(pane_weak) = self
            .cached_views
            .get(&chat_id)
            .map(|entry| entry.pane.downgrade())
        else {
            return;
        };

        let Some(task) = self.resolve_background_task_for_chat(&chat_id, &task_id, cx) else {
            let _ = pane_weak.update(cx, |pane, cx| {
                pane.set_background_task_output(task_id, None, cx);
            });

            return;
        };

        let bridge = self.store.read(cx).runtime().clone();

        fetch_background_task_output_into_pane(&bridge, chat_id, task, pane_weak, task_id, cx);
    }

    pub(super) fn schedule_focus_background_task_sheet(
        &self,
        sheet: &Entity<BackgroundTaskSheet>,
        cx: &mut Context<Self>,
    ) {
        let focus_handle = sheet.focus_handle(cx);
        let window_handle = self.window_handle;

        cx.defer(move |cx| {
            let _ = window_handle.update(cx, |_root, window, cx| {
                window.focus(&focus_handle, cx);
            });
        });
    }

    pub(super) fn open_background_task_sheet(
        &mut self,
        chat_id: ChatId,
        task_id: BackgroundTaskId,
        cx: &mut Context<Self>,
    ) {
        let Some(task) = self.resolve_background_task_for_chat(&chat_id, &task_id, cx) else {
            return;
        };

        self.subagent_sheet = None;

        if let Some((existing_chat_id, sheet, _)) = &self.background_task_sheet
            && existing_chat_id == &chat_id
        {
            let sheet = sheet.clone();

            sheet.update(cx, |sheet, cx| {
                sheet.switch_task(task, cx);
            });

            self.schedule_focus_background_task_sheet(&sheet, cx);

            cx.notify();

            return;
        }

        let bridge = self.store.read(cx).runtime().clone();

        let output_loader: BackgroundTaskOutputLoader =
            Rc::new(move |chat_id, task, cx, on_loaded| {
                bridge.read_background_task_output(chat_id, task, cx, on_loaded);
            });

        let window_visible = self.window_visible;
        let event_chat_id = chat_id.clone();

        let sheet = cx.new(|cx| {
            BackgroundTaskSheet::new(output_loader, chat_id.clone(), task, window_visible, cx)
        });

        let sub = cx.subscribe(&sheet, move |this, _sheet, event, cx| {
            this.handle_background_task_sheet_event(event_chat_id.clone(), event, cx);
        });

        self.schedule_focus_background_task_sheet(&sheet, cx);

        self.background_task_sheet = Some((chat_id, sheet, sub));

        cx.notify();
    }

    pub(super) fn handle_background_task_sheet_event(
        &mut self,
        chat_id: ChatId,
        event: &BackgroundTaskSheetEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            BackgroundTaskSheetEvent::Close => {
                self.background_task_sheet = None;

                cx.notify();
            }
            BackgroundTaskSheetEvent::StopTask(task_id) => {
                self.stop_background_task_for_chat(chat_id, task_id.clone(), cx);
            }
            BackgroundTaskSheetEvent::CopyCommand(cmd) => {
                cx.write_to_clipboard(ClipboardItem::new_string(cmd.to_string()));

                let msg = tr!(cx, "background_task.command_copied");

                self.overlays.toast_ok(msg, None, cx);
            }
        }
    }

    pub(super) fn stop_background_task_for_chat(
        &mut self,
        chat_id: ChatId,
        task_id: BackgroundTaskId,
        cx: &mut Context<Self>,
    ) {
        let bridge = self.store.read(cx).runtime().clone();
        let weak_self = cx.weak_entity();
        let target_chat = chat_id.clone();

        bridge.stop_background_task(chat_id, task_id, cx, move |outcome, async_cx| {
            let _ = weak_self.update(async_cx, |this, cx| {
                if let Some((sheet_chat_id, sheet, _)) = &this.background_task_sheet
                    && sheet_chat_id == &target_chat
                {
                    let sheet = sheet.clone();

                    sheet.update(cx, |sheet, cx| {
                        sheet.mark_stop_finished(cx);
                    });
                }

                this.toast_stop_outcome(
                    outcome,
                    ToastTone::Success,
                    tr!(cx, "background_task.stopped_toast"),
                    tr!(cx, "background_task.stop_unsupported_toast"),
                    tr!(cx, "background_task.cancel"),
                    cx,
                );
            });
        });
    }

    pub(super) fn toast_stop_outcome(
        &self,
        outcome: Result<SubagentStopOutcome, String>,
        stopped_tone: ToastTone,
        stopped_msg: SharedString,
        unsupported_msg: SharedString,
        failed_msg: SharedString,
        cx: &mut Context<Self>,
    ) {
        match outcome {
            Ok(SubagentStopOutcome::Stopped) => {
                self.overlays.toast(stopped_tone, stopped_msg, None, cx);
            }
            Ok(SubagentStopOutcome::NotRunning) => {}
            Ok(SubagentStopOutcome::Unsupported) => {
                self.overlays.toast_warn(unsupported_msg, None, cx);
            }
            Err(err) => {
                self.overlays
                    .toast_err(failed_msg, Some(SharedString::from(err)), cx);
            }
        }
    }
}
