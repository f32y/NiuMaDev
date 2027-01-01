//! Sidebar inline renaming and workspace/chat/terminal lifecycle action dispatch.

use gpui::{Context, Window};
use nmd_app_core::{LifecycleRequest, TabCloseScope};
use nmd_i18n::tr;
use nmd_ui::OverlayMotion;

use crate::app_state::HostTarget;
use crate::views::app_actions::{
    AppActions, apply_chat_rename, apply_terminal_rename, apply_workspace_rename,
};
use crate::views::sidebar_view::{SidebarEvent, SidebarInlineEdit, SidebarView};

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

        self.inline_rename
            .begin(target, current_title, Some(placeholder), window, cx);
        cx.notify();
    }

    pub(super) fn commit_inline_rename(
        &mut self,
        value: String,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some((target, was_focused)) = self.inline_rename.take_target(window, cx) else {
            return;
        };

        if was_focused {
            cx.emit(SidebarEvent::InlineRenameEnded);
        }

        match target {
            SidebarInlineEdit::Terminal(terminal_id) => {
                apply_terminal_rename(&self.store, &self.overlays, &terminal_id, &value, cx);
            }
            SidebarInlineEdit::Chat(chat_id) => {
                apply_chat_rename(&self.store, &self.overlays, &chat_id, &value, cx);
            }
            SidebarInlineEdit::Workspace(workspace_id) => {
                apply_workspace_rename(&self.store, &self.overlays, &workspace_id, &value, cx);
            }
        }

        cx.notify();
    }

    pub(super) fn cancel_rename(&mut self, window: &Window, cx: &mut Context<Self>) {
        if let Some(was_focused) = self.inline_rename.cancel(window, cx) {
            if was_focused {
                cx.emit(SidebarEvent::InlineRenameEnded);
            }
            cx.notify();
        }
    }

    pub(super) fn dispatch_tab_close(&self, scope: TabCloseScope, cx: &mut Context<Self>) {
        AppActions::with_weak_workspace(&self.store, &self.overlays, &self.workspace, cx)
            .request_tab_close(scope);
    }

    pub(super) fn dispatch_lifecycle(
        &self,
        req: LifecycleRequest,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if matches!(
            req,
            LifecycleRequest::CreateChat { .. } | LifecycleRequest::CreateTerminal { .. }
        ) {
            self.remote_peers.update(cx, |rp, cx| {
                rp.set_active_target(HostTarget::Local, cx);
            });
        }

        AppActions::with_weak_workspace(&self.store, &self.overlays, &self.workspace, cx)
            .request_lifecycle(req, window);
    }
}
