//! Unified tab-close, lifecycle, terminal control, bot, workspace, and side-chat action dispatch
//! shared across all desktop shell surfaces.

use gpui::{AnyWindowHandle, App, AppContext, AsyncApp, Entity, SharedString, Window};
use nmd_app_core::{
    LifecycleEffect, LifecyclePlan, LifecycleRequest, TabCloseEffect, TabClosePlan, TabClosePrefs,
    TabCloseScope, ToastMessage, ToastSpec, WorkspaceTabRef, plan_lifecycle, plan_tab_close,
};
use nmd_base::id::{BotId, ChatId, TerminalId, WorkspaceId};
use nmd_i18n::tr;
use nmd_protocol::bot::{BotRecordPatch, BotSummary};
use nmd_protocol::chat::{RewindChatOutcome, RewindScope};
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::WorkspaceConfig;
use nmd_ui::ToastTone;

use crate::app_runtime::AppRuntime;
use crate::app_state::{
    AppState, SideChatEntry, WorkspaceRemovalMode, display_chat_title, terminal_display_title,
};
use crate::views::TerminalControlCommand;
use crate::views::app_actions::AppActions;
use crate::views::app_actions::confirm_bridge::{open_lifecycle_confirm, open_tab_close_confirm};
use crate::views::app_actions::toast_bridge::{
    emit_err_toast, emit_err_toast_async, emit_ok_toast, emit_toast, emit_toast_async,
    resolve_toast_title,
};
use crate::views::workspace_view::chat_session_host::resolve_chat_provider;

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

impl AppActions<'_, '_> {
    pub(crate) fn request_tab_close(&mut self, scope: TabCloseScope) -> TabCloseDispatch {
        let plan = {
            let store = self.store.read(self.target.app());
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
                open_tab_close_confirm(&self.overlays, spec, self.target.app_mut());
                TabCloseDispatch::Prompted
            }
            TabClosePlan::Execute(TabCloseEffect::CloseWindow { quit_app }) => {
                TabCloseDispatch::RequestWindowClose { quit_app }
            }
            TabClosePlan::Execute(effect) => {
                self.execute_tab_close(effect, false);
                TabCloseDispatch::Executed
            }
        }
    }

    pub(crate) fn request_close_active_tab(&mut self) -> Option<TabCloseDispatch> {
        let scope = {
            let cx = self.target.app();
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

        Some(self.request_tab_close(scope))
    }

    /// Executes a tab/drawer/window close effect and optionally disables the matching confirmation
    /// preference. Returns `Some(quit_app)` when the caller must finalize window/app closing.
    pub(crate) fn execute_tab_close(
        &mut self,
        effect: TabCloseEffect,
        persist_dont_ask_again: bool,
    ) -> Option<bool> {
        if persist_dont_ask_again {
            let is_window = matches!(effect, TabCloseEffect::CloseWindow { .. });

            self.store.update(self.target.app_mut(), |s, cx| {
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
            TabCloseEffect::CloseChat(chat_id) => {
                self.store.update(self.target.app_mut(), |s, cx| {
                    s.close_chat_tab(&chat_id, cx)
                })
            }
            TabCloseEffect::CloseTerminal(terminal_id) => {
                self.store.update(self.target.app_mut(), |s, cx| {
                    s.close_terminal_tab(&terminal_id, cx)
                })
            }
            TabCloseEffect::CloseChatDrawer {
                chat_id,
                terminal_id,
            } => match self.target.update_workspace(|ws, cx| {
                ws.close_chat_drawer_and_restore_focus(&terminal_id, &chat_id, cx)
            }) {
                Some(result) => result,
                None => self.store.update(self.target.app_mut(), |s, cx| {
                    s.close_chat_drawer(&chat_id, cx)
                }),
            },
            TabCloseEffect::CloseWorkspaceTabs { workspace_id, keep } => self
                .store
                .update(self.target.app_mut(), |s, cx| {
                    s.close_workspace_tabs_with_keep(&workspace_id, keep.as_ref(), cx)
                })
                .map(|count| {
                    if count > 0 {
                        emit_ok_toast(
                            &self.overlays,
                            ToastMessage::ClosedAllTabs { count },
                            self.target.app_mut(),
                        );
                    }
                }),
            TabCloseEffect::CloseWindow { quit_app } => return Some(quit_app),
        };

        if let Err(err) = result {
            emit_err_toast(
                &self.overlays,
                ToastMessage::CloseFailed,
                err,
                self.target.app_mut(),
            );
        }

        None
    }

    pub(crate) fn request_lifecycle(
        &mut self,
        req: LifecycleRequest,
        window: Option<&mut Window>,
    ) -> LifecycleDispatch {
        let plan = {
            let store = self.store.read(self.target.app());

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
                self.overlays
                    .update(self.target.app_mut(), |o, cx| o.open_add_workspace(cx));
                LifecycleDispatch::Prompted
            }
            LifecyclePlan::Confirm(spec) => {
                open_lifecycle_confirm(&self.overlays, spec, self.target.app_mut());
                LifecycleDispatch::Prompted
            }
            LifecyclePlan::Execute(effect) => {
                self.execute_lifecycle(effect, window);
                LifecycleDispatch::Executed
            }
        }
    }

    pub(crate) fn request_toggle_terminal_drawer(&mut self, chat_id: ChatId) {
        let right_panel_maximized = self
            .store
            .read(self.target.app())
            .is_right_panel_maximized(&chat_id);

        self.request_lifecycle(
            LifecycleRequest::ToggleTerminalDrawer {
                chat_id,
                right_panel_maximized,
            },
            None,
        );
    }

    pub(crate) fn request_toggle_right_sidebar(
        &mut self,
        chat_id: ChatId,
        window: Option<&mut Window>,
    ) {
        let (is_open, has_open_tabs, bot_id) = {
            let store = self.store.read(self.target.app());
            let panel = store.right_panel_state(&chat_id);

            (
                panel.open,
                !panel.open_tabs.is_empty(),
                store.chat_bot_id(&chat_id),
            )
        };

        let (focus_in_right, focus_in_drawer) = match window.as_deref() {
            Some(win) => self
                .target
                .read_workspace(|ws, cx| ws.right_sidebar_and_drawer_focus(win, cx))
                .unwrap_or((false, false)),
            None => (false, false),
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
        );
    }

    pub(crate) fn execute_lifecycle(
        &mut self,
        effect: LifecycleEffect,
        window: Option<&mut Window>,
    ) {
        match effect {
            LifecycleEffect::CreateChat {
                workspace_id,
                provider_id,
                focus_composer,
            } => {
                match self.store.update(self.target.app_mut(), |s, cx| {
                    s.create_chat(workspace_id, provider_id, None, cx)
                }) {
                    Ok(_) if focus_composer => self.focus_composer(window),
                    Ok(_) => {}
                    Err(err) => {
                        emit_err_toast(
                            &self.overlays,
                            ToastMessage::CreateChatFailed,
                            err,
                            self.target.app_mut(),
                        );
                    }
                }
            }
            LifecycleEffect::CreateTerminal {
                workspace_id,
                profile_id,
            } => {
                if let Err(err) = self.store.update(self.target.app_mut(), |s, cx| {
                    s.create_terminal_tab(workspace_id, profile_id, None, cx)
                }) {
                    emit_err_toast(
                        &self.overlays,
                        ToastMessage::CreateTerminalFailed,
                        err,
                        self.target.app_mut(),
                    );
                }
            }
            LifecycleEffect::ArchiveChat { chat_id } => {
                match self
                    .store
                    .update(self.target.app_mut(), |s, cx| s.archive_chat(&chat_id, cx))
                {
                    Ok(()) => emit_ok_toast(
                        &self.overlays,
                        ToastMessage::ChatArchived,
                        self.target.app_mut(),
                    ),
                    Err(err) => emit_err_toast(
                        &self.overlays,
                        ToastMessage::ArchiveFailed,
                        err,
                        self.target.app_mut(),
                    ),
                }
            }
            LifecycleEffect::HibernateChat { chat_id } => {
                self.store.update(self.target.app_mut(), |s, cx| {
                    s.hibernate_chat(&chat_id, cx)
                });
            }
            LifecycleEffect::ResumeChat { chat_id } => {
                self.store
                    .update(self.target.app_mut(), |s, cx| s.resume_chat(&chat_id, cx));
            }
            LifecycleEffect::HibernateTerminal { terminal_id } => {
                self.store.update(self.target.app_mut(), |s, cx| {
                    s.hibernate_terminal(&terminal_id, cx)
                });
            }
            LifecycleEffect::ResumeTerminal { terminal_id } => {
                self.store.update(self.target.app_mut(), |s, cx| {
                    s.resume_terminal(&terminal_id, cx)
                });
            }
            LifecycleEffect::ResetChat { chat_id } => {
                match self
                    .store
                    .update(self.target.app_mut(), |s, cx| s.reset_chat(&chat_id, cx))
                {
                    Ok(_) => {
                        self.target.update_workspace(|ws, cx| {
                            ws.finish_reset_chat(&chat_id, window, cx);
                        });
                    }
                    Err(err) => {
                        emit_err_toast(
                            &self.overlays,
                            ToastMessage::ResetFailed,
                            err,
                            self.target.app_mut(),
                        );
                    }
                }
            }
            LifecycleEffect::HibernateWorkspaceTabs { workspace_id } => {
                let count = self.store.update(self.target.app_mut(), |s, cx| {
                    s.hibernate_workspace_chats(&workspace_id, cx)
                });

                if count > 0 {
                    emit_ok_toast(
                        &self.overlays,
                        ToastMessage::HibernatedAllTabs { count },
                        self.target.app_mut(),
                    );
                }
            }
            LifecycleEffect::DeleteChat { chat_id } => {
                if let Err(err) = self
                    .store
                    .update(self.target.app_mut(), |s, cx| s.delete_chat(&chat_id, cx))
                {
                    emit_err_toast(
                        &self.overlays,
                        ToastMessage::DeleteFailed,
                        err,
                        self.target.app_mut(),
                    );
                }
            }
            LifecycleEffect::DeleteWorkspace {
                workspace_id,
                delete_data,
            } => {
                let mode = if delete_data {
                    WorkspaceRemovalMode::DeleteWithData
                } else {
                    WorkspaceRemovalMode::RemoveOnly
                };

                if let Err(err) = self.store.update(self.target.app_mut(), |s, cx| {
                    s.remove_workspace(&workspace_id, mode, cx)
                }) {
                    emit_err_toast(
                        &self.overlays,
                        ToastMessage::RemoveWorkspaceFailed,
                        err,
                        self.target.app_mut(),
                    );
                }
            }
            LifecycleEffect::DeleteBot {
                bot_id,
                remove_home_dir,
            } => {
                self.delete_bot_async(bot_id, remove_home_dir);
            }
            LifecycleEffect::DeleteSideChat {
                parent_chat_id,
                side_chat_id,
            } => {
                self.target.update_workspace(|ws, cx| {
                    ws.cleanup_deleted_side_chat(&side_chat_id, cx);
                });

                self.store.update(self.target.app_mut(), |s, cx| {
                    s.delete_side_chat(&parent_chat_id, &side_chat_id, cx);
                });
            }
            LifecycleEffect::ToggleTerminalDrawer {
                chat_id,
                unmaximize_right_panel,
            } => {
                if unmaximize_right_panel {
                    self.store.update(self.target.app_mut(), |s, cx| {
                        s.set_right_panel_maximized(&chat_id, false, cx);
                    });
                }

                if let Err(err) = self.store.update(self.target.app_mut(), |s, cx| {
                    s.toggle_chat_drawer(&chat_id, cx)
                }) {
                    emit_err_toast(
                        &self.overlays,
                        ToastMessage::ToggleDrawerFailed,
                        err,
                        self.target.app_mut(),
                    );
                }
            }
            LifecycleEffect::ToggleRightSidebar {
                chat_id,
                next_open,
                auto_open_bot_id,
                focus,
            } => {
                if let Some(bot_id) = auto_open_bot_id {
                    self.store.update(self.target.app_mut(), |s, cx| {
                        s.open_bot_panel_tab(&chat_id, bot_id, cx);
                    });
                } else {
                    self.store.update(self.target.app_mut(), |s, cx| {
                        s.set_right_panel_open(&chat_id, next_open, cx);
                    });
                }

                self.target.update_workspace(|ws, cx| {
                    ws.apply_right_sidebar_focus(focus, window, cx);
                });
            }
            LifecycleEffect::ActivateTempWorkspace { workspace_id } => {
                match self.store.update(self.target.app_mut(), |s, cx| {
                    s.activate_workspace(&workspace_id, cx)
                }) {
                    Ok(true) => emit_ok_toast(
                        &self.overlays,
                        ToastMessage::WorkspaceActivated,
                        self.target.app_mut(),
                    ),
                    Ok(false) => {}
                    Err(err) => emit_err_toast(
                        &self.overlays,
                        ToastMessage::ActivateWorkspaceFailed,
                        err,
                        self.target.app_mut(),
                    ),
                }
            }
            LifecycleEffect::ForkChat {
                chat_id,
                up_to_turn,
                focus_composer,
            } => {
                let win_handle = window.map(|win| win.window_handle());
                self.fork_chat_async(chat_id, up_to_turn, false, focus_composer, win_handle);
            }
            LifecycleEffect::RewindTurn {
                chat_id,
                turn,
                scope,
            } => {
                let win_handle = window.map(|win| win.window_handle());
                self.rewind_turn_async(chat_id, turn, scope, win_handle);
            }
            LifecycleEffect::SubmitCacheExpiredPrompt {
                chat_id,
                text,
                attachments,
                references,
                steer,
            } => {
                self.target.update_workspace(|ws, cx| {
                    ws.submit_prompt_for_active_chat(
                        Some(&chat_id),
                        text,
                        attachments,
                        references,
                        steer,
                        window.as_deref(),
                        cx,
                    );
                });
            }
        }
    }

    pub(crate) fn clear_terminal(&mut self, terminal_id: TerminalId) {
        self.dispatch_terminal_control(TerminalControlCommand::Clear(terminal_id));
    }

    pub(crate) fn restart_terminal(&mut self, terminal_id: TerminalId) {
        self.dispatch_terminal_control(TerminalControlCommand::Restart(terminal_id));
    }

    fn dispatch_terminal_control(&mut self, command: TerminalControlCommand) {
        self.target.update_workspace(|ws, cx| {
            ws.execute_terminal_control(command, cx);
        });
    }

    /// Adds a workspace directory via `AppState` and emits localized error (and optional success)
    /// toasts.
    pub(crate) fn add_workspace(
        &mut self,
        path: String,
        name: Option<String>,
        toast_on_success: bool,
    ) -> Result<WorkspaceConfig, String> {
        let cx = self.target.app_mut();

        match self
            .store
            .update(cx, |store, cx| store.add_workspace(path, name, cx))
        {
            Ok(workspace) => {
                if toast_on_success {
                    let mut spec = ToastSpec::ok(ToastMessage::WorkspaceAdded);
                    spec.detail = Some(workspace.name.clone());
                    emit_toast(&self.overlays, spec, cx);
                }

                Ok(workspace)
            }
            Err(err) => {
                let detail = err.to_string();
                emit_err_toast(&self.overlays, ToastMessage::WorkspaceInvalid, &detail, cx);
                Err(detail)
            }
        }
    }

    /// Toggles a bot's paused flag in the runtime and reports save errors with a localized toast.
    pub(crate) fn toggle_bot_paused(&mut self, bot_id: BotId, paused: bool) {
        let cx = self.target.app_mut();

        if !self.store.read(cx).bots_enabled() {
            return;
        }

        let runtime = self.store.read(cx).runtime().clone();
        let patch = BotRecordPatch {
            paused: Some(paused),
            ..BotRecordPatch::default()
        };

        let fut =
            runtime.call_bot_service(
                cx,
                move |svc| async move { svc.update_bot(bot_id, patch).await },
            );

        let overlays = self.overlays.downgrade();

        cx.spawn(async move |cx| {
            if let Err(err) = fut.await {
                emit_err_toast_async(&overlays, ToastMessage::BotSaveFailed, err, cx);
            }
        })
        .detach();
    }

    /// Opens an existing chat for `summary` (unless `force_new`) or creates a new bot chat using
    /// `resolve_chat_provider`.
    pub(crate) fn open_or_create_bot_chat(
        &mut self,
        summary: &BotSummary,
        force_new: bool,
        open_panel: bool,
    ) {
        let cx = self.target.app_mut();

        if !self.store.read(cx).bots_enabled() {
            return;
        }

        let bot = summary.bot.clone();

        if !force_new {
            let existing_chat_id = {
                let s = self.store.read(cx);

                bot.home_chat_id
                    .as_ref()
                    .filter(|id| s.has_open_chat(id))
                    .cloned()
                    .or_else(|| {
                        s.bot_chats(&bot.id)
                            .first()
                            .map(|chat| chat.chat_id.clone())
                    })
            };

            if let Some(chat_id) = existing_chat_id {
                self.store.update(cx, |store, cx| {
                    store.select_chat(&chat_id, cx);
                    if open_panel {
                        store.open_bot_panel_tab(&chat_id, bot.id.clone(), cx);
                    }
                });

                return;
            }
        }

        let (runtime, provider) = resolve_chat_provider(&self.store, &bot.provider_id, cx);

        let Some(provider) = provider else {
            emit_toast(
                &self.overlays,
                ToastSpec::err(ToastMessage::BotProviderRequired, None),
                cx,
            );
            return;
        };

        let set_home = bot.home_chat_id.is_none();
        let title = (!force_new).then(|| bot.name.clone());

        let create_fut = runtime.create_bot_chat(bot, provider, title, set_home, cx);
        let store = self.store.downgrade();
        let overlays = self.overlays.downgrade();

        cx.spawn(async move |cx| match create_fut.await {
            Ok(record) => {
                let _ = store.update(cx, |store, cx| {
                    store.upsert_bot_chat_summary(record, true, open_panel, cx);
                });
            }
            Err(err) => {
                emit_err_toast_async(&overlays, ToastMessage::BotSaveFailed, err, cx);
            }
        })
        .detach();
    }

    /// Creates a side chat under `parent_chat_id`, running `on_ok` inside `window_handle` on
    /// success or `on_err` plus a localized error toast on failure.
    pub(crate) fn spawn_create_side_chat(
        &mut self,
        parent_chat_id: ChatId,
        window_handle: AnyWindowHandle,
        on_ok: impl FnOnce(SideChatEntry, &mut Window, &mut App) + 'static,
        on_err: impl FnOnce(&mut AsyncApp) + 'static,
    ) {
        let cx = self.target.app_mut();
        let task = self
            .store
            .update(cx, |s, cx| s.create_side_chat(&parent_chat_id, None, cx));
        let overlays = self.overlays.downgrade();

        cx.spawn(async move |cx| match task.await {
            Ok(entry) => {
                let _ = window_handle.update(cx, |_, window, cx| {
                    on_ok(entry, window, cx);
                });
            }
            Err(err) => {
                on_err(cx);
                emit_err_toast_async(&overlays, ToastMessage::SideChatCreateFailed, err, cx);
            }
        })
        .detach();
    }

    pub(crate) fn fork_chat_async(
        &mut self,
        chat_id: ChatId,
        up_to_turn: Option<u32>,
        clear_composer_draft: bool,
        focus_composer: bool,
        window_handle: Option<AnyWindowHandle>,
    ) {
        let task = self.store.update(self.target.app_mut(), |s, cx| {
            s.fork_chat_from_turn(&chat_id, up_to_turn, cx)
        });
        let overlays = self.overlays.downgrade();
        let workspace = self.target.weak_workspace();

        self.target
            .app_mut()
            .spawn(async move |cx| match task.await {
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

    fn delete_bot_async(&mut self, bot_id: BotId, remove_home_dir: bool) {
        let cx = self.target.app_mut();

        if !self.store.read(cx).bots_enabled() {
            return;
        }

        let runtime = self.store.read(cx).runtime().clone();
        let delete_id = bot_id.clone();
        let delete_fut = runtime.call_bot_service(cx, move |svc| async move {
            svc.delete_bot(delete_id, remove_home_dir).await
        });
        let store_weak = self.store.downgrade();
        let overlays_weak = self.overlays.downgrade();

        cx.spawn(async move |cx| match delete_fut.await {
            Ok(deleted_chat_ids) => {
                let _ = store_weak.update(cx, |store, cx| {
                    store.remove_deleted_bot_state(&bot_id, &deleted_chat_ids, cx);
                });

                emit_toast_async(&overlays_weak, ToastSpec::ok(ToastMessage::BotDeleted), cx);
            }
            Err(err) => {
                emit_err_toast_async(&overlays_weak, ToastMessage::DeleteFailed, err, cx);
            }
        })
        .detach();
    }

    fn rewind_turn_async(
        &mut self,
        chat_id: ChatId,
        turn: u32,
        scope: RewindScope,
        window_handle: Option<AnyWindowHandle>,
    ) {
        let workspace_weak = self.target.weak_workspace();
        let cx = self.target.app_mut();

        let Some((bridge, workspace_id, provider, is_side_chat)) =
            resolve_rewind_context(&self.store, &chat_id, cx)
        else {
            let detail = resolve_toast_title(&ToastMessage::RewindProviderNotFound, cx);

            emit_toast(
                &self.overlays,
                ToastSpec::err(ToastMessage::RewindFailed, Some(detail.to_string())),
                cx,
            );

            return;
        };

        let overlays_weak = self.overlays.downgrade();
        let target_chat = chat_id.clone();

        bridge.rewind_chat(
            chat_id,
            workspace_id,
            provider,
            turn,
            scope,
            cx,
            move |result, async_cx| match result {
                Ok(outcome) => {
                    if let Some(draft) = outcome.restored_prompt.clone()
                        && let (Some(win_handle), Some(ws_weak)) = (window_handle, workspace_weak)
                    {
                        let _ = async_cx.update_window(win_handle, |_, window, cx| {
                            let _ = ws_weak.update(cx, |workspace, cx| {
                                workspace.load_rewound_draft_for_chat(
                                    &target_chat,
                                    is_side_chat,
                                    &draft,
                                    window,
                                    cx,
                                );
                            });
                        });
                    }

                    let _ = overlays_weak.update(async_cx, |o, cx| {
                        let msg = format_rewind_success_toast(&outcome, cx);
                        o.push_toast(ToastTone::Success, msg, None, cx);
                    });
                }
                Err(err) => {
                    emit_err_toast_async(&overlays_weak, ToastMessage::RewindFailed, err, async_cx);
                }
            },
        );
    }

    pub(crate) fn focus_composer(&mut self, window: Option<&mut Window>) {
        if let Some(window) = window {
            if let Some(handle) = self
                .target
                .read_workspace(|ws, cx| ws.composer_focus_handle(cx))
            {
                window.focus(&handle, self.target.app_mut());
            }
        } else {
            self.target
                .update_workspace(|ws, cx| ws.schedule_focus_composer_on_interaction(cx));
        }
    }
}

fn resolve_rewind_context(
    store: &Entity<AppState>,
    chat_id: &ChatId,
    cx: &App,
) -> Option<(AppRuntime, WorkspaceId, ProviderConfig, bool)> {
    let state = store.read(cx);
    let (workspace_id, provider_id, is_side_chat) = state.chat_workspace_and_provider(chat_id)?;
    let provider = state.provider_by_id(&provider_id)?.clone();

    Some((
        state.runtime().clone(),
        workspace_id,
        provider,
        is_side_chat,
    ))
}

fn format_rewind_success_toast(outcome: &RewindChatOutcome, cx: &App) -> SharedString {
    let turn = outcome.target_turn;
    let file_count = outcome.files_changed.as_ref().map(Vec::len);

    match outcome.scope {
        RewindScope::ConversationOnly => tr!(cx, "chat.rewound_conversation_toast", turn = turn),
        RewindScope::FilesOnly => match file_count {
            Some(count) if count > 0 => {
                tr!(
                    cx,
                    "chat.rewound_files_count_toast",
                    count = count,
                    turn = turn
                )
            }
            _ => tr!(cx, "chat.rewound_files_toast", turn = turn),
        },
        RewindScope::ConversationAndFiles => match file_count {
            Some(count) if count > 0 => {
                tr!(
                    cx,
                    "chat.rewound_both_files_toast",
                    turn = turn,
                    count = count
                )
            }
            _ => tr!(cx, "chat.rewound_both_toast", turn = turn),
        },
    }
}
