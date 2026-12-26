//! Sidebar inline renaming and workspace/chat/terminal lifecycle action dispatch.

use gpui::{Context, Focusable, Window};
use nmd_app_core::{LifecycleRequest, TabCloseScope, ToastMessage};
use nmd_i18n::tr;
use nmd_ui::OverlayMotion;

use super::super::app_actions::{AppActions, emit_err_toast};
use super::{SidebarInlineEdit, SidebarView};

impl SidebarView {
    pub(super) fn start_inline_rename(
        &mut self,
        target: SidebarInlineEdit,
        current_title: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.context_menu.close(
            OverlayMotion::POPOVER_EXIT_DURATION,
            |this| &mut this.context_menu,
            cx,
        );

        let placeholder = match &target {
            SidebarInlineEdit::Chat(_) => tr!(cx, "chat.title_placeholder"),
            SidebarInlineEdit::Terminal(_) => tr!(cx, "terminal.title_placeholder"),
            SidebarInlineEdit::Workspace(_) => tr!(cx, "workspace.name_placeholder"),
        };

        self.editing_target = Some(target);
        let value = current_title.to_string();

        self.rename_input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, cx);
            input.set_text(value, window, cx);
            input.select_all_text(window, cx);
            let handle = input.focus_handle(cx);
            window.focus(&handle, cx);
        });

        cx.notify();
    }

    fn release_rename_focus_if_focused(&self, window: &Window, cx: &mut Context<Self>) {
        if self
            .rename_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
        {
            cx.emit(super::SidebarEvent::InlineRenameEnded);
        }
    }

    pub(super) fn commit_inline_rename(
        &mut self,
        value: String,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.editing_target.take() else {
            return;
        };

        self.release_rename_focus_if_focused(window, cx);
        let trimmed = value.trim().to_string();

        let rename_res = match target {
            SidebarInlineEdit::Terminal(terminal_id) => {
                // Submitting an empty custom title restores automatic shell/OSC title updates.
                let raw = (!trimmed.is_empty()).then_some(trimmed.as_str());
                self.store
                    .update(cx, |store, cx| store.rename_terminal(&terminal_id, raw, cx))
            }
            SidebarInlineEdit::Chat(chat_id) => {
                // Submitting an empty custom title restores automatic harness title updates.
                let raw = (!trimmed.is_empty()).then_some(trimmed.as_str());
                self.store
                    .update(cx, |store, cx| store.rename_chat(&chat_id, raw, cx))
            }
            SidebarInlineEdit::Workspace(workspace_id) if !trimmed.is_empty() => {
                let existing = self
                    .store
                    .read(cx)
                    .workspaces()
                    .iter()
                    .find(|ws| ws.id == workspace_id)
                    .cloned();

                if let Some(mut workspace) = existing {
                    workspace.name = trimmed;
                    self.store
                        .update(cx, |store, cx| store.update_workspace(workspace, cx))
                        .map(|_| ())
                } else {
                    Ok(())
                }
            }
            SidebarInlineEdit::Workspace(_) => Ok(()),
        };

        if let Err(err) = rename_res {
            emit_err_toast(&self.overlays, ToastMessage::RenameFailed, err, cx);
        }

        cx.notify();
    }

    pub(super) fn cancel_rename(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.editing_target.take().is_some() {
            self.release_rename_focus_if_focused(window, cx);
            cx.notify();
        }
    }

    pub(super) fn dispatch_tab_close(&self, scope: TabCloseScope, cx: &mut Context<Self>) {
        AppActions::with_weak_workspace(&self.store, &self.overlays, &self.workspace)
            .request_tab_close(scope, cx);
    }

    pub(super) fn dispatch_lifecycle(
        &self,
        req: LifecycleRequest,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        AppActions::with_weak_workspace(&self.store, &self.overlays, &self.workspace)
            .request_lifecycle(req, window, cx);
    }
}
