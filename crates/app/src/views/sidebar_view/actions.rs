//! Sidebar inline renaming and workspace/chat/terminal lifecycle action dispatch.

use gpui::{Context, Focusable, Window};
use nmd_base::id::{ChatId, ProviderId, TerminalId, TerminalProfileId, WorkspaceId};
use nmd_i18n::tr;
use nmd_ui::OverlayMotion;

use super::super::settings_helpers::OverlayToastExt;
use super::{SidebarInlineEdit, SidebarView};

impl SidebarView {
    pub(super) fn start_rename(
        &mut self,
        chat_id: ChatId,
        current_title: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.context_menu.close(
            OverlayMotion::POPOVER_EXIT_DURATION,
            |this| &mut this.context_menu,
            cx,
        );

        self.editing_target = Some(SidebarInlineEdit::Chat(chat_id));

        let title = current_title.to_string();
        let placeholder = tr!(cx, "chat.title_placeholder");

        self.rename_input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, cx);
            input.set_text(title, window, cx);
            input.select_all_text(window, cx);

            let handle = input.focus_handle(cx);

            window.focus(&handle, cx);
        });

        cx.notify();
    }

    pub(super) fn start_terminal_rename(
        &mut self,
        terminal_id: TerminalId,
        current_title: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.context_menu.close(
            OverlayMotion::POPOVER_EXIT_DURATION,
            |this| &mut this.context_menu,
            cx,
        );

        self.editing_target = Some(SidebarInlineEdit::Terminal(terminal_id));

        let title = current_title.to_string();
        let placeholder = tr!(cx, "terminal.title_placeholder");

        self.rename_input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, cx);
            input.set_text(title, window, cx);
            input.select_all_text(window, cx);

            let handle = input.focus_handle(cx);

            window.focus(&handle, cx);
        });

        cx.notify();
    }

    pub(super) fn start_workspace_rename(
        &mut self,
        workspace_id: WorkspaceId,
        current_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.context_menu.close(
            OverlayMotion::POPOVER_EXIT_DURATION,
            |this| &mut this.context_menu,
            cx,
        );

        self.editing_target = Some(SidebarInlineEdit::Workspace(workspace_id));

        let name = current_name.to_string();
        let placeholder = tr!(cx, "workspace.name_placeholder");

        self.rename_input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, cx);
            input.set_text(name, window, cx);
            input.select_all_text(window, cx);

            let handle = input.focus_handle(cx);

            window.focus(&handle, cx);
        });

        cx.notify();
    }

    pub(super) fn commit_inline_rename(
        &mut self,
        value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.editing_target.take() else {
            return;
        };

        if self
            .rename_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
        {
            window.blur(cx);
        }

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
            self.overlays
                .toast_err("Rename failed", Some(err.to_string().into()), cx);
        }

        cx.notify();
    }

    pub(super) fn cancel_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing_target.take().is_some() {
            if self
                .rename_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            {
                window.blur(cx);
            }

            cx.notify();
        }
    }

    pub(super) fn create_chat_or_prompt_workspace(
        &self,
        workspace_id: Option<WorkspaceId>,
        provider_id: Option<ProviderId>,
        cx: &mut Context<Self>,
    ) {
        if self.store.read(cx).workspaces().is_empty() {
            self.overlays
                .update(cx, |overlays, cx| overlays.open_add_workspace(cx));

            return;
        }

        if let Err(err) = self.store.update(cx, |store, cx| {
            store.create_chat(workspace_id, provider_id, None, cx)
        }) {
            self.overlays.toast_err(
                "Failed to create conversation",
                Some(err.to_string().into()),
                cx,
            );
        }
    }

    pub(super) fn create_terminal_or_prompt_workspace(
        &self,
        workspace_id: Option<WorkspaceId>,
        profile_id: Option<TerminalProfileId>,
        cx: &mut Context<Self>,
    ) {
        if self.store.read(cx).workspaces().is_empty() {
            self.overlays
                .update(cx, |overlays, cx| overlays.open_add_workspace(cx));

            return;
        }

        if let Err(err) = self.store.update(cx, |store, cx| {
            store.create_terminal_tab(workspace_id, profile_id, None, cx)
        }) {
            let title = tr!(cx, "terminal.create_failed");

            self.overlays
                .toast_err(title, Some(err.to_string().into()), cx);
        }
    }

    pub(super) fn request_hibernate_or_resume_terminal(
        &self,
        terminal_id: TerminalId,
        display_title: String,
        is_hibernated: bool,
        cx: &mut Context<Self>,
    ) {
        if is_hibernated {
            self.store
                .update(cx, |store, cx| store.resume_terminal(&terminal_id, cx));

            return;
        }

        self.overlays.update(cx, |overlays, cx| {
            overlays.confirm_hibernate_terminal(terminal_id, display_title, cx);
        });
    }

    pub(super) fn request_close_terminal(
        &self,
        terminal_id: TerminalId,
        display_title: String,
        cx: &mut Context<Self>,
    ) {
        let (is_busy, confirm_pref) = {
            let store = self.store.read(cx);

            let busy = store
                .terminal_by_id(&terminal_id)
                .is_some_and(|term| term.busy && !term.hibernated);

            (busy, store.preferences().confirm_before_close_tab)
        };

        if is_busy || confirm_pref {
            self.overlays.update(cx, |overlays, cx| {
                overlays.confirm_close_terminal(terminal_id, display_title, is_busy, cx);
            });

            return;
        }

        if let Err(err) = self
            .store
            .update(cx, |store, cx| store.close_terminal_tab(&terminal_id, cx))
        {
            self.overlays
                .toast_err("Close failed", Some(err.to_string().into()), cx);
        }
    }

    pub(super) fn request_hibernate_or_resume_chat(
        &self,
        chat_id: ChatId,
        display_title: String,
        is_hibernated: bool,
        cx: &mut Context<Self>,
    ) {
        if is_hibernated {
            self.store
                .update(cx, |store, cx| store.resume_chat(&chat_id, cx));

            return;
        }

        if self.store.read(cx).is_chat_id_busy(&chat_id) {
            self.overlays.update(cx, |overlays, cx| {
                overlays.confirm_hibernate_chat(chat_id, display_title, cx);
            });

            return;
        }

        self.store
            .update(cx, |store, cx| store.hibernate_chat(&chat_id, cx));
    }

    pub(super) fn request_archive_chat(
        &self,
        chat_id: ChatId,
        display_title: String,
        cx: &mut Context<Self>,
    ) {
        if self.store.read(cx).is_chat_id_busy(&chat_id) {
            self.overlays.update(cx, |overlays, cx| {
                overlays.confirm_archive_chat(chat_id, display_title, cx);
            });

            return;
        }

        match self
            .store
            .update(cx, |store, cx| store.archive_chat(&chat_id, cx))
        {
            Ok(()) => {
                let title = tr!(cx, "chat.archived_toast");

                self.overlays.toast_ok(title, None, cx);
            }
            Err(err) => {
                self.overlays
                    .toast_err("Archive failed", Some(err.to_string().into()), cx);
            }
        }
    }

    pub(super) fn request_close_chat(
        &self,
        chat_id: ChatId,
        display_title: String,
        cx: &mut Context<Self>,
    ) {
        let (is_busy, confirm_pref) = {
            let store = self.store.read(cx);

            (
                store.is_chat_id_busy(&chat_id),
                store.preferences().confirm_before_close_tab,
            )
        };

        if is_busy || confirm_pref {
            self.overlays.update(cx, |overlays, cx| {
                overlays.confirm_close_chat(chat_id, display_title, is_busy, cx);
            });

            return;
        }

        if let Err(err) = self
            .store
            .update(cx, |store, cx| store.close_chat_tab(&chat_id, cx))
        {
            self.overlays
                .toast_err("Close failed", Some(err.to_string().into()), cx);
        }
    }

    pub(super) fn request_hibernate_workspace_chats(
        &self,
        workspace_id: WorkspaceId,
        name: String,
        cx: &mut Context<Self>,
    ) {
        let (non_hibernated, busy_count) = {
            let store = self.store.read(cx);

            (
                store.non_hibernated_tab_count_in_workspace(&workspace_id),
                store.busy_tab_count_in_workspace(&workspace_id),
            )
        };

        if non_hibernated == 0 {
            return;
        }

        if busy_count > 0 {
            self.overlays.update(cx, |overlays, cx| {
                overlays.confirm_hibernate_workspace_chats(workspace_id, name, busy_count, cx);
            });

            return;
        }

        let count = self.store.update(cx, |store, cx| {
            store.hibernate_workspace_chats(&workspace_id, cx)
        });

        if count > 0 {
            let title = tr!(cx, "workspace.hibernated_all_toast", count = count);

            self.overlays.toast_ok(title, None, cx);
        }
    }

    pub(super) fn request_close_workspace_tabs(
        &self,
        workspace_id: WorkspaceId,
        name: String,
        cx: &mut Context<Self>,
    ) {
        let (tab_count, busy_count, confirm_pref) = {
            let store = self.store.read(cx);

            (
                store.closable_tab_count_in_workspace(&workspace_id),
                store.closable_busy_tab_count_in_workspace(&workspace_id),
                store.preferences().confirm_before_close_tab,
            )
        };

        if tab_count == 0 {
            return;
        }

        if busy_count > 0 || confirm_pref {
            self.overlays.update(cx, |overlays, cx| {
                overlays.confirm_close_workspace_tabs(
                    workspace_id,
                    name,
                    tab_count,
                    busy_count,
                    cx,
                );
            });

            return;
        }

        match self.store.update(cx, |store, cx| {
            store.close_workspace_tabs(&workspace_id, cx)
        }) {
            Ok(count) if count > 0 => {
                let title = tr!(cx, "workspace.closed_all_toast", count = count);

                self.overlays.toast_ok(title, None, cx);
            }
            Ok(_) => {}
            Err(err) => {
                self.overlays
                    .toast_err("Close failed", Some(err.to_string().into()), cx);
            }
        }
    }
}
