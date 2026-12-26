//! Unified tab-close and lifecycle action dispatch shared across all desktop shell surfaces.

use gpui::{AnyWindowHandle, App, Entity, Window};
use nmd_app_core::{
    LifecycleEffect, LifecyclePlan, LifecycleRequest, TabCloseEffect, TabClosePlan, TabClosePrefs,
    TabCloseScope, ToastMessage, ToastSpec, WorkspaceTabRef, plan_lifecycle, plan_tab_close,
};
use nmd_base::id::ChatId;
use nmd_i18n::tr;

use super::AppActions;
use super::confirm_bridge::{open_lifecycle_confirm, open_tab_close_confirm};
use super::toast_bridge::{emit_err_toast, emit_err_toast_async, emit_ok_toast, emit_toast_async};
use crate::app_state::{display_chat_title, terminal_display_title};

/// Result of planning and dispatching a tab, drawer, or window close request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TabCloseDispatch {
    NoOp,
    Prompted,
    Executed,
    RequestWindowClose { quit_app: bool },
}

/// Result of planning and dispatching a lifecycle request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LifecycleDispatch {
    NoOp,
    Prompted,
    Executed,
}

impl AppActions<'_> {
    pub(crate) fn request_tab_close(&self, scope: TabCloseScope, cx: &mut App) -> TabCloseDispatch {
        let plan = {
            let store = self.store.read(cx);
            let prefs = store.preferences();

            plan_tab_close(
                scope,
                store.chats(),
                store.terminals(),
                TabClosePrefs {
                    confirm_before_close_tab: prefs.confirm_before_close_tab,
                    confirm_before_close_window: prefs.confirm_before_close_window,
                },
            )
        };

        match plan {
            TabClosePlan::NoOp => TabCloseDispatch::NoOp,
            TabClosePlan::Confirm(spec) => {
                open_tab_close_confirm(self.overlays, spec, cx);
                TabCloseDispatch::Prompted
            }
            TabClosePlan::Execute(TabCloseEffect::CloseWindow { quit_app }) => {
                TabCloseDispatch::RequestWindowClose { quit_app }
            }
            TabClosePlan::Execute(effect) => {
                self.execute_tab_close(effect, false, cx);
                TabCloseDispatch::Executed
            }
        }
    }

    pub(crate) fn request_close_active_tab(&self, cx: &mut App) -> Option<TabCloseDispatch> {
        let scope = {
            let store = self.store.read(cx);

            if let Some(term) = store.active_terminal() {
                let profiles = store.merged_terminal_profiles();
                let fallback = tr!(cx, "terminal.default_title").to_string();

                Some(TabCloseScope::Single {
                    tab: WorkspaceTabRef::Terminal(term.id.clone()),
                    title: terminal_display_title(term, &profiles, &fallback),
                })
            } else {
                store.active_chat().map(|chat| TabCloseScope::Single {
                    tab: WorkspaceTabRef::Chat(chat.chat_id.clone()),
                    title: display_chat_title(&chat.title, cx).to_string(),
                })
            }
        }?;

        Some(self.request_tab_close(scope, cx))
    }

    /// Executes a tab/drawer/window close effect and optionally disables the matching confirmation
    /// preference. Returns `Some(quit_app)` when the caller must finalize window/app closing.
    pub(crate) fn execute_tab_close(
        &self,
        effect: TabCloseEffect,
        persist_dont_ask_again: bool,
        cx: &mut App,
    ) -> Option<bool> {
        if persist_dont_ask_again {
            let is_window = matches!(effect, TabCloseEffect::CloseWindow { .. });

            self.store.update(cx, |s, cx| {
                s.update_prefs(
                    |prefs| {
                        if is_window {
                            prefs.confirm_before_close_window = Some(false);
                        } else {
                            prefs.confirm_before_close_tab = Some(false);
                        }
                    },
                    cx,
                );
            });
        }

        let result = match effect {
            TabCloseEffect::CloseChat(chat_id) => self
                .store
                .update(cx, |s, cx| s.close_chat_tab(&chat_id, cx)),
            TabCloseEffect::CloseTerminal(terminal_id) => self
                .store
                .update(cx, |s, cx| s.close_terminal_tab(&terminal_id, cx)),
            TabCloseEffect::CloseChatDrawer {
                chat_id,
                terminal_id,
            } => match &self.workspace {
                Some(workspace) => workspace.update(cx, |ws, cx| {
                    ws.close_chat_drawer_and_restore_focus(&terminal_id, &chat_id, cx)
                }),
                None => self
                    .store
                    .update(cx, |s, cx| s.close_chat_drawer(&chat_id, cx)),
            },
            TabCloseEffect::CloseWorkspaceTabs { workspace_id, keep } => self
                .store
                .update(cx, |s, cx| {
                    s.close_workspace_tabs_with_keep(&workspace_id, keep.as_ref(), cx)
                })
                .map(|count| {
                    if count > 0 {
                        emit_ok_toast(self.overlays, ToastMessage::ClosedAllTabs { count }, cx);
                    }
                }),
            TabCloseEffect::CloseWindow { quit_app } => return Some(quit_app),
        };

        if let Err(err) = result {
            emit_err_toast(self.overlays, ToastMessage::CloseFailed, err, cx);
        }

        None
    }

    pub(crate) fn request_lifecycle(
        &self,
        req: LifecycleRequest,
        window: Option<&mut Window>,
        cx: &mut App,
    ) -> LifecycleDispatch {
        let plan = {
            let store = self.store.read(cx);

            let side_chats = match &req {
                LifecycleRequest::DeleteSideChat { parent_chat_id, .. } => {
                    store.side_chats_for_parent(parent_chat_id)
                }
                _ => &[],
            };

            plan_lifecycle(
                req,
                store.chats(),
                store.terminals(),
                side_chats,
                !store.workspaces().is_empty(),
            )
        };

        match plan {
            LifecyclePlan::NoOp => LifecycleDispatch::NoOp,
            LifecyclePlan::OpenAddWorkspace => {
                self.overlays.update(cx, |o, cx| o.open_add_workspace(cx));
                LifecycleDispatch::Prompted
            }
            LifecyclePlan::Confirm(spec) => {
                open_lifecycle_confirm(self.overlays, spec, cx);
                LifecycleDispatch::Prompted
            }
            LifecyclePlan::Execute(effect) => {
                self.execute_lifecycle(effect, window, cx);
                LifecycleDispatch::Executed
            }
        }
    }

    pub(crate) fn request_toggle_terminal_drawer(&self, chat_id: ChatId, cx: &mut App) {
        let right_panel_maximized = self.store.read(cx).is_right_panel_maximized(&chat_id);

        self.request_lifecycle(
            LifecycleRequest::ToggleTerminalDrawer {
                chat_id,
                right_panel_maximized,
            },
            None,
            cx,
        );
    }

    pub(crate) fn request_toggle_right_sidebar(
        &self,
        chat_id: ChatId,
        window: Option<&mut Window>,
        cx: &mut App,
    ) {
        let (is_open, has_open_tabs, bot_id) = {
            let store = self.store.read(cx);
            let panel = store.right_panel_state(&chat_id);

            (
                panel.open,
                !panel.open_tabs.is_empty(),
                store.chat_bot_id(&chat_id),
            )
        };

        let (focus_in_right, focus_in_drawer) = match (&self.workspace, window.as_deref()) {
            (Some(ws), Some(win)) => ws.read(cx).right_sidebar_and_drawer_focus(win, cx),
            _ => (false, false),
        };

        self.request_lifecycle(
            LifecycleRequest::ToggleRightSidebar {
                chat_id,
                is_open,
                has_open_tabs,
                bot_id,
                focus_in_right,
                focus_in_drawer,
            },
            window,
            cx,
        );
    }

    pub(crate) fn execute_lifecycle(
        &self,
        effect: LifecycleEffect,
        window: Option<&mut Window>,
        cx: &mut App,
    ) {
        match effect {
            LifecycleEffect::CreateChat {
                workspace_id,
                provider_id,
                focus_composer,
            } => {
                match self.store.update(cx, |s, cx| {
                    s.create_chat(workspace_id, provider_id, None, cx)
                }) {
                    Ok(_) if focus_composer => self.focus_composer(window, cx),
                    Ok(_) => {}
                    Err(err) => {
                        emit_err_toast(self.overlays, ToastMessage::CreateChatFailed, err, cx);
                    }
                }
            }
            LifecycleEffect::CreateTerminal {
                workspace_id,
                profile_id,
            } => {
                if let Err(err) = self.store.update(cx, |s, cx| {
                    s.create_terminal_tab(workspace_id, profile_id, None, cx)
                }) {
                    emit_err_toast(self.overlays, ToastMessage::CreateTerminalFailed, err, cx);
                }
            }
            LifecycleEffect::ArchiveChat { chat_id } => {
                match self.store.update(cx, |s, cx| s.archive_chat(&chat_id, cx)) {
                    Ok(()) => emit_ok_toast(self.overlays, ToastMessage::ChatArchived, cx),
                    Err(err) => emit_err_toast(self.overlays, ToastMessage::ArchiveFailed, err, cx),
                }
            }
            LifecycleEffect::HibernateChat { chat_id } => {
                self.store
                    .update(cx, |s, cx| s.hibernate_chat(&chat_id, cx));
            }
            LifecycleEffect::ResumeChat { chat_id } => {
                self.store.update(cx, |s, cx| s.resume_chat(&chat_id, cx));
            }
            LifecycleEffect::HibernateTerminal { terminal_id } => {
                self.store
                    .update(cx, |s, cx| s.hibernate_terminal(&terminal_id, cx));
            }
            LifecycleEffect::ResumeTerminal { terminal_id } => {
                self.store
                    .update(cx, |s, cx| s.resume_terminal(&terminal_id, cx));
            }
            LifecycleEffect::HibernateWorkspaceTabs { workspace_id } => {
                let count = self
                    .store
                    .update(cx, |s, cx| s.hibernate_workspace_chats(&workspace_id, cx));

                if count > 0 {
                    emit_ok_toast(self.overlays, ToastMessage::HibernatedAllTabs { count }, cx);
                }
            }
            LifecycleEffect::DeleteSideChat {
                parent_chat_id,
                side_chat_id,
            } => {
                if let Some(workspace) = &self.workspace {
                    workspace.update(cx, |ws, cx| {
                        ws.cleanup_deleted_side_chat(&side_chat_id, cx);
                    });
                }

                self.store.update(cx, |s, cx| {
                    s.delete_side_chat(&parent_chat_id, &side_chat_id, cx);
                });
            }
            LifecycleEffect::ToggleTerminalDrawer {
                chat_id,
                unmaximize_right_panel,
            } => {
                if unmaximize_right_panel {
                    self.store.update(cx, |s, cx| {
                        s.set_right_panel_maximized(&chat_id, false, cx);
                    });
                }

                if let Err(err) = self
                    .store
                    .update(cx, |s, cx| s.toggle_chat_drawer(&chat_id, cx))
                {
                    emit_err_toast(self.overlays, ToastMessage::ToggleDrawerFailed, err, cx);
                }
            }
            LifecycleEffect::ToggleRightSidebar {
                chat_id,
                next_open,
                auto_open_bot_id,
                focus,
            } => {
                if let Some(bot_id) = auto_open_bot_id {
                    self.store.update(cx, |s, cx| {
                        s.open_bot_panel_tab(&chat_id, bot_id, cx);
                    });
                } else {
                    self.store.update(cx, |s, cx| {
                        s.set_right_panel_open(&chat_id, next_open, cx);
                    });
                }

                if let Some(workspace) = &self.workspace {
                    workspace.update(cx, |ws, cx| {
                        ws.apply_right_sidebar_focus(focus, window, cx);
                    });
                }
            }
            LifecycleEffect::ActivateTempWorkspace { workspace_id } => {
                match self
                    .store
                    .update(cx, |s, cx| s.activate_workspace(&workspace_id, cx))
                {
                    Ok(true) => emit_ok_toast(self.overlays, ToastMessage::WorkspaceActivated, cx),
                    Ok(false) => {}
                    Err(err) => emit_err_toast(
                        self.overlays,
                        ToastMessage::ActivateWorkspaceFailed,
                        err,
                        cx,
                    ),
                }
            }
            LifecycleEffect::ForkChat {
                chat_id,
                up_to_turn,
                focus_composer,
            } => {
                let win_handle = window.map(|win| win.window_handle());
                self.fork_chat_async(chat_id, up_to_turn, false, focus_composer, win_handle, cx);
            }
        }
    }

    pub(crate) fn fork_chat_async(
        &self,
        chat_id: ChatId,
        up_to_turn: Option<u32>,
        clear_composer_draft: bool,
        focus_composer: bool,
        window_handle: Option<AnyWindowHandle>,
        cx: &mut App,
    ) {
        let task = self
            .store
            .update(cx, |s, cx| s.fork_chat_from_turn(&chat_id, up_to_turn, cx));
        let overlays = self.overlays.downgrade();
        let workspace = self.workspace.as_ref().map(Entity::downgrade);

        cx.spawn(async move |cx| match task.await {
            Ok(_) => {
                if let Some(turn) = up_to_turn {
                    emit_toast_async(
                        &overlays,
                        ToastSpec::ok(ToastMessage::ForkedTurn { turn }),
                        cx,
                    );
                }

                if let Some(ws_weak) = workspace {
                    if let Some(win_handle) = window_handle {
                        let _ = win_handle.update(cx, |_, window, cx| {
                            if let Some(ws) = ws_weak.upgrade() {
                                if clear_composer_draft {
                                    ws.update(cx, |ws, cx| {
                                        ws.clear_draft_and_focus_composer(window, cx);
                                    });
                                } else if focus_composer {
                                    let handle = ws.read(cx).composer_focus_handle(cx);
                                    window.focus(&handle, cx);
                                }
                            }
                        });
                    } else if focus_composer {
                        let _ = ws_weak.update(cx, |ws, cx| {
                            ws.schedule_focus_composer_on_interaction(cx);
                        });
                    }
                }
            }
            Err(err) => {
                emit_err_toast_async(&overlays, ToastMessage::ForkFailed, err, cx);
            }
        })
        .detach();
    }

    fn focus_composer(&self, window: Option<&mut Window>, cx: &mut App) {
        let Some(workspace) = &self.workspace else {
            return;
        };

        if let Some(window) = window {
            let handle = workspace.read(cx).composer_focus_handle(cx);
            window.focus(&handle, cx);
        } else {
            workspace.update(cx, |ws, cx| ws.schedule_focus_composer_on_interaction(cx));
        }
    }
}
