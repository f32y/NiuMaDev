//! Subagent and background task inspector sheet orchestration and prompt responses.

use std::rc::Rc;

use gpui::{
    App, AppContext, AsyncApp, ClipboardItem, Context, FocusHandle, Focusable, SharedString,
};
use nmd_app_core::{InteractionSurface, PromptResponseKind};
use nmd_base::id::{BackgroundTaskId, ChatId, SubagentId};
use nmd_chat_ui::{
    BackgroundTaskOutputLoader, BackgroundTaskSheet, BackgroundTaskSheetEvent, ChatViewEvent,
};
use nmd_i18n::tr;
use nmd_protocol::chat::{BackgroundTask, SubagentStopOutcome};
use nmd_protocol::state::ChatWidthPreference;
use nmd_ui::{OverlayMotion, ToastTone};

use crate::views::app_actions::{dispatch_prompt_response, handle_invalid_url};
use crate::views::settings_helpers::OverlayToastExt;
use crate::views::subagent_sheet::{SubagentSheet, SubagentSheetEvent, SubagentSheetInit};
use crate::views::workspace_view::WorkspaceView;
use crate::views::workspace_view::chat_session_host::{
    PromptResponsePayload, clear_panel_prompt_submitting, find_background_task_in_chat_view,
    focus_handle_deferred, load_background_task_output_for_view,
};

impl WorkspaceView {
    pub(super) fn open_subagent_sheet(
        &mut self,
        chat_id: ChatId,
        subagent_id: SubagentId,
        cx: &mut Context<Self>,
    ) {
        let closed_bg_sheet = self.background_task_sheet.take().is_some();
        self.chat_state_mut(&chat_id).open_subagent_id = Some(subagent_id.clone());

        if let Some((existing_chat_id, sheet, _)) = self.active_subagent_sheet()
            && existing_chat_id == &chat_id
        {
            let sheet = sheet.clone();
            sheet.update(cx, |s, cx| s.switch_subagent(subagent_id, cx));
            self.schedule_focus_handle(sheet.focus_handle(cx), cx);

            if closed_bg_sheet {
                cx.notify();
            }

            return;
        }

        let (all_subagents, pending_permissions, pending_questions, pending_url_elicitations) =
            self.chat_view_for_chat(&chat_id, cx).map_or_else(
                || (Vec::new(), Vec::new(), Vec::new(), Vec::new()),
                |pane| {
                    let slots = pane.read(cx).slots();

                    (
                        slots.subagents.clone().unwrap_or_default(),
                        slots.pending_permissions.clone(),
                        slots.pending_questions.clone().unwrap_or_default(),
                        slots.pending_url_elicitations.clone().unwrap_or_default(),
                    )
                },
            );

        let chat_cwd = {
            let store = self.store.read(cx);

            store
                .chats()
                .iter()
                .find(|c| c.chat_id == chat_id)
                .map(|c| c.cwd.clone())
                .or_else(|| {
                    self.active_chat_id.as_ref().and_then(|parent_id| {
                        store
                            .side_chats_for_parent(parent_id)
                            .iter()
                            .find(|sc| sc.chat_id == chat_id)
                            .map(|sc| sc.cwd.clone())
                    })
                })
        };

        let active_ws = self.last_slice.active_workspace.as_ref();
        let workspace_name = active_ws.map_or_else(
            || SharedString::from("Workspace"),
            |ws| SharedString::from(ws.name.clone()),
        );
        let workspace_root = active_ws.map(|ws| SharedString::from(ws.root_path.clone()));

        let (bridge, window_runtime) = {
            let s = self.store.read(cx);
            (s.runtime().clone(), s.window_runtime().clone())
        };

        let overlays = self.overlays.clone();
        let window_handle = self.window_handle;
        let image_loader = Some(bridge.image_byte_loader(cx));
        let html_loader = Some(bridge.html_document_loader());
        let (chat_width, auto_load_external_images) = (
            self.last_slice.chat_width,
            self.last_slice.auto_load_external_images,
        );
        let sheet_chat_id = chat_id.clone();

        let sheet = cx.new(|cx| {
            SubagentSheet::new(
                SubagentSheetInit {
                    bridge,
                    overlays,
                    chat_id: sheet_chat_id,
                    subagent_id,
                    chat_cwd,
                    workspace_name,
                    workspace_root,
                    image_loader,
                    html_loader,
                    chat_width,
                    auto_load_external_images,
                    window_handle,
                    window_runtime,
                    all_subagents,
                    pending_permissions,
                    pending_questions,
                    pending_url_elicitations,
                },
                cx,
            )
        });

        let event_chat_id = chat_id.clone();
        let sub = cx.subscribe(&sheet, move |this, _, event, cx| {
            this.handle_subagent_sheet_event(event_chat_id.clone(), event, cx);
        });
        self.schedule_focus_handle(sheet.focus_handle(cx), cx);
        self.subagent_sheet.open((chat_id, sheet, sub), cx);
    }

    pub(super) fn close_subagent_sheet(
        &mut self,
        forget_for_chat: bool,
        restore_composer_focus: bool,
        cx: &mut Context<Self>,
    ) {
        let Some((chat_id, sheet)) = self
            .active_subagent_sheet()
            .map(|(chat_id, sheet, _)| (chat_id.clone(), sheet.clone()))
        else {
            return;
        };

        sheet.update(cx, |s, cx| s.set_open(false, cx));

        self.subagent_sheet.close(
            OverlayMotion::DIALOG_EXIT_DURATION,
            |this| &mut this.subagent_sheet,
            cx,
        );

        if forget_for_chat {
            self.update_chat_state(&chat_id, |s| s.open_subagent_id = None);
        }

        if restore_composer_focus {
            self.schedule_focus_composer(cx);
        }
    }

    pub(super) fn sync_subagent_sheet_for_active_chat(
        &mut self,
        chat_id: &ChatId,
        chat_width: ChatWidthPreference,
        cx: &mut Context<Self>,
    ) {
        if self
            .background_task_sheet
            .as_ref()
            .is_some_and(|(id, _, _)| !self.sheet_belongs_to_active_chat(id, chat_id, cx))
        {
            self.background_task_sheet = None;
        }

        if self
            .subagent_sheet
            .current()
            .is_some_and(|((id, _, _), _)| !self.sheet_belongs_to_active_chat(id, chat_id, cx))
        {
            self.subagent_sheet.close_immediately(cx);
        }

        if let Some((_, sheet, _)) = self.active_subagent_sheet() {
            let auto_load = self.last_slice.auto_load_external_images;
            sheet.clone().update(cx, |s, cx| {
                s.set_chat_width(chat_width, cx);
                s.set_auto_load_external_images(auto_load, cx);
            });
        } else if let Some(saved_id) = self
            .chat_states
            .get(chat_id)
            .and_then(|s| s.open_subagent_id.clone())
        {
            self.open_subagent_sheet(chat_id.clone(), saved_id, cx);
        }
    }

    pub(super) fn schedule_focus_handle(&self, focus_handle: FocusHandle, cx: &mut Context<Self>) {
        focus_handle_deferred(self.window_handle, focus_handle, false, cx);
    }

    fn clear_prompt_submitting(
        &self,
        from_composer: bool,
        kind: PromptResponseKind,
        request_id: &str,
        cx: &mut Context<Self>,
    ) {
        if from_composer {
            let panel = self.composer.read(cx).prompt_cards().clone();
            clear_panel_prompt_submitting(kind, &panel, request_id, cx);
        } else if let Some((_, sheet, _)) = self.active_subagent_sheet() {
            sheet.clone().update(cx, |s, cx| match kind {
                PromptResponseKind::Permission => s.clear_permission_submitting(request_id, cx),
                PromptResponseKind::Question => s.clear_question_submitting(request_id, cx),
                PromptResponseKind::UrlElicitation => s.clear_url_submitting(request_id, cx),
            });
        }
    }

    pub(super) fn dispatch_prompt_response(
        &self,
        chat_id: Option<ChatId>,
        request_id: &str,
        payload: PromptResponsePayload,
        from_composer: bool,
        cx: &mut Context<Self>,
    ) {
        let kind = payload.kind();

        let Some(id) = chat_id else {
            self.clear_prompt_submitting(from_composer, kind, request_id, cx);
            return;
        };

        let req_id = request_id.to_string();
        let req_id_done = req_id.clone();
        let weak_self = cx.weak_entity();

        dispatch_prompt_response(
            &self.store,
            &self.overlays,
            id,
            req_id,
            payload,
            cx,
            move |result, async_cx| {
                if result.is_err() {
                    let _ = weak_self.update(async_cx, |this, cx| {
                        this.clear_prompt_submitting(from_composer, kind, &req_id_done, cx);
                    });
                }
            },
        );
    }

    pub(super) fn handle_subagent_sheet_event(
        &mut self,
        chat_id: ChatId,
        event: &SubagentSheetEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            SubagentSheetEvent::Close => self.close_subagent_sheet(true, true, cx),
            SubagentSheetEvent::FocusSheet => {
                if let Some((_, sheet, _)) = self.active_subagent_sheet() {
                    self.schedule_focus_handle(sheet.focus_handle(cx), cx);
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
            SubagentSheetEvent::StopSubagent(id) => {
                self.stop_subagent_for_chat(chat_id, id.clone(), cx);
            }
            SubagentSheetEvent::OpenBackgroundTask(id) => {
                self.open_background_task_sheet(chat_id, id.clone(), cx);
            }
            SubagentSheetEvent::StopBackgroundTask(id) => {
                self.stop_background_task_for_chat(chat_id, id.clone(), cx);
            }
            SubagentSheetEvent::InvalidUrl { title, detail } => {
                handle_invalid_url(
                    &self.overlays,
                    InteractionSurface::SubagentSheet,
                    title.as_ref(),
                    detail.as_ref(),
                    cx,
                );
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
            _ => {
                if let Some((req_id, payload)) = PromptResponsePayload::from_subagent_event(event) {
                    self.dispatch_prompt_response(Some(chat_id), req_id, payload, false, cx);
                }
            }
        }
    }

    pub(super) fn resolve_background_task_for_chat(
        &self,
        chat_id: &ChatId,
        task_id: &BackgroundTaskId,
        cx: &App,
    ) -> Option<BackgroundTask> {
        if let Some(pane) = self.chat_view_for_chat(chat_id, cx)
            && let Some(task) = find_background_task_in_chat_view(pane.read(cx), task_id)
        {
            return Some(task);
        }

        if let Some((sheet_chat_id, sheet, _)) = self.active_subagent_sheet()
            && sheet_chat_id == chat_id
        {
            return find_background_task_in_chat_view(sheet.read(cx).chat_view().read(cx), task_id);
        }

        None
    }

    pub(super) fn load_inline_background_task_output(
        &mut self,
        chat_id: ChatId,
        task_id: BackgroundTaskId,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self.chat_view_for_chat(&chat_id, cx) else {
            return;
        };
        let bridge = self.store.read(cx).runtime().clone();
        load_background_task_output_for_view(&bridge, chat_id, &pane, task_id, cx);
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

        self.subagent_sheet.close_immediately(cx);

        if let Some((existing_chat_id, sheet, _)) = &self.background_task_sheet
            && existing_chat_id == &chat_id
        {
            let sheet = sheet.clone();
            sheet.update(cx, |s, cx| s.switch_task(task, cx));
            self.schedule_focus_handle(sheet.focus_handle(cx), cx);
            cx.notify();
            return;
        }

        let bridge = self.store.read(cx).runtime().clone();
        let output_loader: BackgroundTaskOutputLoader =
            Rc::new(move |chat_id, task, cx, on_loaded| {
                bridge.read_background_task_output(chat_id, task, cx, on_loaded);
            });

        let window_visible = self.window_runtime.window_visible;
        let event_chat_id = chat_id.clone();
        let sheet = cx.new(|cx| {
            BackgroundTaskSheet::new(output_loader, chat_id.clone(), task, window_visible, cx)
        });
        let sub = cx.subscribe(&sheet, move |this, _, event, cx| {
            this.handle_background_task_sheet_event(event_chat_id.clone(), event, cx);
        });

        self.schedule_focus_handle(sheet.focus_handle(cx), cx);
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

    fn make_sheet_stop_callback(
        target_chat: ChatId,
        is_subagent: bool,
        cx: &Context<Self>,
    ) -> impl FnOnce(Result<SubagentStopOutcome, String>, &mut AsyncApp) + 'static {
        let weak = cx.weak_entity();

        move |outcome, async_cx| {
            let _ = weak.update(async_cx, |this, cx| {
                this.finish_sheet_stop(&target_chat, is_subagent, outcome, cx);
            });
        }
    }

    pub(super) fn stop_subagent_for_chat(
        &mut self,
        chat_id: ChatId,
        subagent_id: SubagentId,
        cx: &mut Context<Self>,
    ) {
        let bridge = self.store.read(cx).runtime().clone();
        let on_done = Self::make_sheet_stop_callback(chat_id.clone(), true, cx);
        bridge.stop_subagent(chat_id, subagent_id, cx, on_done);
    }

    pub(super) fn stop_background_task_for_chat(
        &mut self,
        chat_id: ChatId,
        task_id: BackgroundTaskId,
        cx: &mut Context<Self>,
    ) {
        let bridge = self.store.read(cx).runtime().clone();
        let on_done = Self::make_sheet_stop_callback(chat_id.clone(), false, cx);
        bridge.stop_background_task(chat_id, task_id, cx, on_done);
    }

    fn finish_sheet_stop(
        &self,
        target_chat: &ChatId,
        is_subagent: bool,
        outcome: Result<SubagentStopOutcome, String>,
        cx: &mut Context<Self>,
    ) {
        if is_subagent {
            if let Some((id, sheet, _)) = self.active_subagent_sheet()
                && id == target_chat
            {
                sheet.clone().update(cx, |s, cx| s.mark_stop_finished(cx));
            }
        } else if let Some((id, sheet, _)) = &self.background_task_sheet
            && id == target_chat
        {
            sheet.clone().update(cx, |s, cx| s.mark_stop_finished(cx));
        }

        let (tone, stopped, unsupported, failed) = if is_subagent {
            (
                ToastTone::Info,
                tr!(cx, "subagent.stopped_toast"),
                tr!(cx, "subagent.stop_unsupported_toast"),
                tr!(cx, "subagent.stop_failed_toast"),
            )
        } else {
            (
                ToastTone::Success,
                tr!(cx, "background_task.stopped_toast"),
                tr!(cx, "background_task.stop_unsupported_toast"),
                tr!(cx, "background_task.cancel"),
            )
        };

        match outcome {
            Ok(SubagentStopOutcome::Stopped) => self.overlays.toast(tone, stopped, None, cx),
            Ok(SubagentStopOutcome::NotRunning) => {}
            Ok(SubagentStopOutcome::Unsupported) => self.overlays.toast_warn(unsupported, None, cx),
            Err(err) => self
                .overlays
                .toast_err(failed, Some(SharedString::from(err)), cx),
        }
    }
}
