//! Hosted terminal lifecycle, drawer synchronization, PTY spawning, and terminal views.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use gpui::{
    AppContext, ClipboardItem, Context, Entity, FocusHandle, Focusable, InteractiveElement,
    IntoElement, ParentElement, SharedString, Styled, Subscription, div, px,
};
use nmd_base::id::{ChatId, TerminalId, TerminalProfileId, WorkspaceId};
use nmd_base::path::parse_file_uri_to_local_path;
use nmd_i18n::tr;
use nmd_protocol::terminal::TerminalPreferencesPatch;
use nmd_storage::records::WorkspaceConfig;
use nmd_terminal::{
    LinkTarget, PtySize, SessionConfig, TerminalEventReceiver, TerminalSession,
    find_terminal_profile, format_terminal_context_for_agent,
};
use nmd_terminal_ui::{
    TerminalActionLabels, TerminalConfig, TerminalPane, TerminalPaneEvent, TerminalTheme,
    WakeReceiver, WakeSignal, create_wake_hook, terminal_profile_icon,
};
use nmd_ui::{
    ActiveTheme, Button, IconName, PaneSlot, PromptCaretIndicator, StatusPlaceholderCard, UiTone,
};

use super::super::settings_helpers::OverlayToastExt;
use super::super::terminal_panes::{
    TerminalDrawerAction, build_terminal_action_labels, build_terminal_config,
    build_terminal_drawer_labels, build_terminal_header_state, build_terminal_theme,
};
use super::WorkspaceView;
use crate::app_state::{TerminalRuntimeState, TerminalSummary};
use crate::utils::local_path_to_native_path_buf;

pub(super) struct HostedTerminal {
    pub(super) pane: Entity<TerminalPane>,
    pub(super) profile_id: Option<TerminalProfileId>,
    pub(super) workspace_id: WorkspaceId,
    pub(super) _sub: Subscription,
}

impl WorkspaceView {
    pub(super) fn prune_hosted_terminals(&mut self, cx: &mut Context<Self>) -> bool {
        let store = self.store.read(cx);
        let terminals = store.terminals();
        let prev_hosted = self.hosted_terminals.len();

        self.hosted_terminals
            .retain(|id, _| terminals.iter().any(|t| &t.id == id && !t.hibernated));

        self.terminal_pending
            .retain(|id, _| terminals.iter().any(|t| &t.id == id && !t.hibernated));

        self.hosted_terminals.len() != prev_hosted
    }

    pub(super) fn visible_terminal_summary(&self) -> Option<TerminalSummary> {
        if let Some(term) = self.last_slice.active_terminal.as_ref()
            && !term.hibernated
        {
            return Some(term.clone());
        }

        if self
            .last_slice
            .active_chat
            .as_ref()
            .is_some_and(|chat| !chat.hibernated)
            && let Some(drawer) = self.last_slice.active_chat_drawer.as_ref()
            && drawer.is_drawer_open()
            && !drawer.hibernated
        {
            return Some(drawer.clone());
        }

        None
    }

    pub(super) fn sync_active_terminals(&mut self, cx: &mut Context<Self>) {
        self.prune_hosted_terminals(cx);

        let visible_term = self.visible_terminal_summary();

        let active_tab_id = self
            .last_slice
            .active_terminal
            .as_ref()
            .filter(|term| !term.hibernated)
            .map(|term| term.id.clone());

        if active_tab_id != self.active_terminal_id {
            self.active_terminal_id = active_tab_id.clone();

            if let Some(term_id) = active_tab_id
                && self.hosted_terminals.contains_key(&term_id)
            {
                self.schedule_focus_terminal(term_id, cx);
            }
        }

        if let Some(term) = &visible_term
            && !self.hosted_terminals.contains_key(&term.id)
            && term.state == TerminalRuntimeState::Dormant
            && !self
                .terminal_pending
                .get(&term.id)
                .is_some_and(|p| p.spawn_error.is_some())
        {
            self.spawn_terminal(term.clone(), cx);
        }

        self.sync_terminal_visibility(cx);
        self.sync_drawer_pane(cx);
    }

    pub(super) fn sync_terminal_visibility(&self, cx: &mut Context<Self>) {
        let visible_id = self.visible_terminal_summary().map(|term| term.id);

        for (id, hosted) in &self.hosted_terminals {
            let is_vis = self.window_visible && visible_id.as_ref() == Some(id);

            hosted.pane.update(cx, |pane, cx| {
                pane.set_visible(is_vis, cx);
            });
        }
    }

    pub(super) fn sync_drawer_pane(&self, cx: &mut Context<Self>) {
        let show_drawer = self
            .last_slice
            .active_chat
            .as_ref()
            .is_some_and(|chat| !chat.hibernated);

        if show_drawer
            && let Some(drawer) = self.last_slice.active_chat_drawer.as_ref()
            && drawer.is_drawer_open()
            && !drawer.hibernated
        {
            let fallback = tr!(cx, "terminal.default_title");
            let profiles = self.store.read(cx).merged_terminal_profiles();
            let display_title = SharedString::from(drawer.display_title(&profiles, &fallback));

            let profile_icon =
                find_terminal_profile(&profiles, drawer.profile_id.as_ref().map(|id| id.as_str()))
                    .map(|profile| profile.icon);

            let hosted_pane = self
                .hosted_terminals
                .get(&drawer.id)
                .map(|entry| entry.pane.clone());

            let spawn_error = self
                .terminal_pending
                .get(&drawer.id)
                .and_then(|p| p.spawn_error.clone());

            let header = build_terminal_header_state(drawer, display_title, profile_icon, cx);
            let labels = build_terminal_drawer_labels(cx);

            self.terminal_drawer_pane.update(cx, |pane, cx| {
                pane.sync(Some(header), labels, hosted_pane, spawn_error, cx);
            });
        } else {
            // Preserve the drawer visual while collapsing on the same chat so it slides out
            // cleanly instead of flashing blank; CollapsiblePane unmounts it once settled at 0px.
            let keep_during_collapse = show_drawer
                && self.animate_terminal_drawer
                && !cx.reduce_motion()
                && self
                    .last_slice
                    .active_chat_drawer
                    .as_ref()
                    .is_some_and(|drawer| {
                        !drawer.hibernated && self.hosted_terminals.contains_key(&drawer.id)
                    });

            if !keep_during_collapse {
                let labels = build_terminal_drawer_labels(cx);

                self.terminal_drawer_pane.update(cx, |pane, cx| {
                    pane.sync(None, labels, None, None, cx);
                });
            }
        }
    }

    pub(super) fn schedule_focus_terminal(&self, terminal_id: TerminalId, cx: &mut Context<Self>) {
        let weak_self = cx.weak_entity();
        let window_handle = self.window_handle;

        cx.defer(move |cx| {
            let Some(this) = weak_self.upgrade() else {
                return;
            };

            let focus_handle = {
                let view = this.read(cx);

                if view.overlays.read(cx).has_blocking_modal() {
                    return;
                }

                let Some(hosted) = view.hosted_terminals.get(&terminal_id) else {
                    return;
                };

                hosted.pane.read(cx).focus_handle(cx)
            };

            let _ = window_handle.update(cx, |_root, window, cx| {
                window.focus(&focus_handle, cx);
            });
        });
    }

    pub(super) fn spawn_terminal(&mut self, summary: TerminalSummary, cx: &mut Context<Self>) {
        #[cfg(test)]
        if !self.allow_local_pty_spawn {
            return;
        }

        if let Some(pending) = self.terminal_pending.get_mut(&summary.id) {
            pending.spawn_error = None;
        }

        self.prune_terminal_pending_if_empty(&summary.id);

        self.store.update(cx, |store, cx| {
            store.set_terminal_runtime_state(
                &summary.id,
                TerminalRuntimeState::Spawning,
                None,
                None,
                cx,
            );
        });

        let (
            registry,
            data_dir,
            profile,
            workspace_root,
            config,
            term_theme,
            labels,
            shell_integration,
        ) = {
            let store = self.store.read(cx);
            let bridge = store.runtime();
            let registry = bridge.ensure_terminal_registry(cx);
            let data_dir = bridge.data_dir().map(PathBuf::from);
            let profiles = store.merged_terminal_profiles();

            let profile = nmd_terminal::find_terminal_profile(
                &profiles,
                summary.profile_id.as_deref().map(str::as_ref),
            )
            .cloned();

            let ws_root = store
                .workspaces()
                .iter()
                .find(|ws| ws.id == summary.workspace_id)
                .map(|ws| ws.root_path.as_str());

            let workspace_root = ws_root
                .filter(|root| !root.trim().is_empty())
                .map(str::to_string);

            let config = build_terminal_config(store, ws_root);
            let term_theme = build_terminal_theme(store, summary.profile_id.as_ref(), cx.theme());
            let labels = build_terminal_action_labels(cx);
            let shell_integration = store.preferences().terminal.shell_integration;

            (
                registry,
                data_dir,
                profile,
                workspace_root,
                config,
                term_theme,
                labels,
                shell_integration,
            )
        };

        let shell_cmd = profile
            .as_ref()
            .map(|p| p.command.clone())
            .filter(|cmd| !cmd.trim().is_empty())
            .or_else(|| (!summary.shell.trim().is_empty()).then(|| summary.shell.clone()));

        let args = profile.as_ref().map(|p| p.args.clone()).unwrap_or_default();

        let env: Vec<(String, String)> = profile
            .as_ref()
            .map(|p| p.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();

        let starting_title = profile.as_ref().map(|p| p.name.clone());
        let (wake_hook, wake_signal, wake_rx) = create_wake_hook();
        let token = registry.begin_spawn(&summary.id);

        let session_config = SessionConfig {
            shell: shell_cmd,
            args,
            cwd: (!summary.cwd.trim().is_empty()).then(|| summary.cwd.clone()),
            fallback_cwd: workspace_root,
            env,
            starting_title,
            size: PtySize::default(),
            palette: term_theme.palette,
            cursor_shape: config.cursor_shape,
            command_blocks: config.command_blocks,
            shell_integration,
            data_dir,
            visible: true,
            wake: Some(wake_hook),
            suppress_frame_ready_events: true,
            ..SessionConfig::default()
        };

        let term_id = summary.id.clone();
        let workspace_id = summary.workspace_id.clone();
        let profile_id = summary.profile_id.clone();
        let bg_id = term_id.clone();
        let bg_registry = Arc::clone(&registry);

        let bg_task = cx
            .background_executor()
            .spawn(async move { bg_registry.spawn_local_for(bg_id, token, session_config) });

        cx.spawn(async move |this, cx| {
            let result = bg_task.await;

            let _ = this.update(cx, |this, cx| {
                let still_valid = this
                    .store
                    .read(cx)
                    .terminal_by_id(&term_id)
                    .is_some_and(|term| !term.hibernated);

                match result {
                    Ok(Some((session, events))) if still_valid => {
                        this.mount_terminal_session(
                            term_id,
                            workspace_id,
                            profile_id,
                            session,
                            events,
                            Some((wake_signal, wake_rx)),
                            config,
                            term_theme,
                            labels,
                            cx,
                        );
                    }
                    Ok(Some((session, _))) => {
                        session.shutdown();
                    }
                    Ok(None) => {}
                    Err(err) => {
                        let msg = err.to_string();

                        this.terminal_pending_mut(&term_id).spawn_error = Some(msg.clone());

                        this.store.update(cx, |store, cx| {
                            store.set_terminal_runtime_state(
                                &term_id,
                                TerminalRuntimeState::Exited(None),
                                None,
                                None,
                                cx,
                            );
                        });

                        let msg_title = tr!(cx, "terminal.spawn_failed");

                        this.overlays
                            .toast_err(msg_title, Some(SharedString::from(msg)), cx);

                        this.sync_drawer_pane(cx);

                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn mount_terminal_session(
        &mut self,
        terminal_id: TerminalId,
        workspace_id: WorkspaceId,
        profile_id: Option<TerminalProfileId>,
        session: TerminalSession,
        events: TerminalEventReceiver,
        wake: Option<(WakeSignal, WakeReceiver)>,
        config: TerminalConfig,
        term_theme: TerminalTheme,
        labels: TerminalActionLabels,
        cx: &mut Context<Self>,
    ) -> Entity<TerminalPane> {
        let uses_conpty = session.uses_conpty();
        let initial_frame = session.latest_frame();
        let grid = (initial_frame.cols, initial_frame.rows);

        // Register test-injected sessions so hibernation, diagnostics, and window close cover them.
        if let Some(registry) = self.store.read(cx).runtime().terminal_registry()
            && registry.get(&terminal_id).is_none()
        {
            registry.insert_session(terminal_id.clone(), session.clone());
        }

        let pane =
            cx.new(|cx| TerminalPane::new(session, events, wake, config, term_theme, labels, cx));

        let event_term_id = terminal_id.clone();

        let sub = cx.subscribe(&pane, move |this, _pane, event, cx| {
            this.handle_terminal_pane_event(&event_term_id, event, cx);
        });

        self.hosted_terminals.insert(
            terminal_id.clone(),
            HostedTerminal {
                pane: pane.clone(),
                profile_id,
                workspace_id,
                _sub: sub,
            },
        );

        let pending_cmd = if let Some(pending) = self.terminal_pending.get_mut(&terminal_id) {
            pending.spawn_error = None;

            pending.pending_paste.take()
        } else {
            None
        };

        self.prune_terminal_pending_if_empty(&terminal_id);

        self.store.update(cx, |store, cx| {
            store.set_terminal_runtime_state(
                &terminal_id,
                TerminalRuntimeState::Running,
                Some(uses_conpty),
                Some(grid),
                cx,
            );
        });

        if let Some(pending_cmd) = pending_cmd {
            pane.read(cx).paste_command_without_executing(&pending_cmd);
        }

        self.sync_terminal_visibility(cx);
        self.sync_drawer_pane(cx);

        if self
            .visible_terminal_summary()
            .is_some_and(|term| term.id == terminal_id)
        {
            self.schedule_focus_terminal(terminal_id, cx);
        }

        cx.notify();

        pane
    }

    pub(super) fn clear_terminal(&mut self, terminal_id: &TerminalId, cx: &mut Context<Self>) {
        if let Some(hosted) = self.hosted_terminals.get(terminal_id) {
            hosted.pane.update(cx, |pane, cx| {
                pane.clear_terminal(cx);
            });
        }
    }

    pub(super) fn restart_terminal(&mut self, terminal_id: &TerminalId, cx: &mut Context<Self>) {
        if let Some(registry) = self.store.read(cx).runtime().terminal_registry() {
            registry.remove_and_shutdown(terminal_id);
        }

        self.hosted_terminals.remove(terminal_id);

        if let Some(pending) = self.terminal_pending.get_mut(terminal_id) {
            pending.spawn_error = None;
        }

        self.prune_terminal_pending_if_empty(terminal_id);

        self.store.update(cx, |store, cx| {
            store.set_terminal_runtime_state(
                terminal_id,
                TerminalRuntimeState::Dormant,
                None,
                None,
                cx,
            );
        });

        if let Some(summary) = self.store.read(cx).terminal_by_id(terminal_id).cloned()
            && !summary.hibernated
        {
            self.spawn_terminal(summary, cx);
        }

        self.sync_drawer_pane(cx);

        cx.notify();
    }

    pub(super) fn propagate_terminal_preferences(&self, cx: &mut Context<Self>) {
        let updates: Vec<(Entity<TerminalPane>, TerminalConfig, TerminalTheme)> = {
            let store = self.store.read(cx);
            let ui_theme = cx.theme();

            self.hosted_terminals
                .values()
                .map(|hosted| {
                    let ws_root = store
                        .workspaces()
                        .iter()
                        .find(|ws| ws.id == hosted.workspace_id)
                        .map(|ws| ws.root_path.as_str());

                    let config = build_terminal_config(store, ws_root);
                    let theme = build_terminal_theme(store, hosted.profile_id.as_ref(), ui_theme);

                    (hosted.pane.clone(), config, theme)
                })
                .collect()
        };

        for (pane, config, theme) in updates {
            pane.update(cx, |pane, cx| {
                pane.set_config(config, cx);
                pane.set_theme(theme, cx);
            });
        }
    }

    pub(super) fn propagate_terminal_themes(&self, cx: &mut Context<Self>) {
        let updates: Vec<(Entity<TerminalPane>, TerminalTheme)> = {
            let store = self.store.read(cx);
            let ui_theme = cx.theme();

            self.hosted_terminals
                .values()
                .map(|hosted| {
                    let theme = build_terminal_theme(store, hosted.profile_id.as_ref(), ui_theme);

                    (hosted.pane.clone(), theme)
                })
                .collect()
        };

        for (pane, theme) in updates {
            pane.update(cx, |pane, cx| {
                pane.set_theme(theme, cx);
            });
        }
    }

    pub(super) fn propagate_terminal_labels(&self, cx: &mut Context<Self>) {
        let labels = build_terminal_action_labels(cx);

        let panes: Vec<Entity<TerminalPane>> = self
            .hosted_terminals
            .values()
            .map(|hosted| hosted.pane.clone())
            .collect();

        for pane in panes {
            let labels_clone = labels.clone();

            pane.update(cx, |pane, cx| {
                pane.set_labels(labels_clone, cx);
            });
        }
    }

    pub(super) fn handle_terminal_drawer_action(
        &mut self,
        action: &TerminalDrawerAction,
        cx: &mut Context<Self>,
    ) {
        match action {
            TerminalDrawerAction::Promote(term_id) => {
                let term_id = term_id.clone();

                let result = self.store.update(cx, |store, cx| {
                    store.promote_terminal_drawer_to_tab(&term_id, cx)
                });

                if let Err(err) = result {
                    let msg = tr!(cx, "terminal.promote_failed");

                    self.overlays
                        .toast_err(msg, Some(err.to_string().into()), cx);
                }
            }
            TerminalDrawerAction::Clear(term_id) => {
                self.clear_terminal(term_id, cx);
            }
            TerminalDrawerAction::Restart(term_id) => {
                self.restart_terminal(term_id, cx);
            }
            TerminalDrawerAction::Minimize(term_id) => {
                let chat_id = self
                    .store
                    .read(cx)
                    .terminals()
                    .iter()
                    .find(|summary| &summary.id == term_id)
                    .and_then(|summary| summary.drawer_chat_id().cloned());

                if let Some(chat_id) = chat_id {
                    self.store.update(cx, |store, cx| {
                        store.minimize_chat_drawer(&chat_id, cx);
                    });
                }
            }
            TerminalDrawerAction::Close(term_id) => {
                let chat_id = self
                    .store
                    .read(cx)
                    .terminals()
                    .iter()
                    .find(|summary| &summary.id == term_id)
                    .and_then(|summary| summary.drawer_chat_id().cloned());

                if let Some(chat_id) = chat_id {
                    let result = self.close_chat_drawer_and_restore_focus(term_id, &chat_id, cx);

                    if let Err(err) = result {
                        self.overlays
                            .toast_err("Close failed", Some(err.to_string().into()), cx);
                    }
                }
            }
        }
    }

    fn close_chat_drawer_and_restore_focus(
        &mut self,
        terminal_id: &TerminalId,
        chat_id: &ChatId,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let closing_focus = (self.active_chat_id.as_ref() == Some(chat_id)
            && self.terminal_drawer_open)
            .then(|| {
                self.hosted_terminals.get(terminal_id).map(|hosted| {
                    let pane = hosted.pane.read(cx);

                    (pane.is_focused(), pane.focus_handle(cx))
                })
            })
            .flatten();

        let result = self
            .store
            .update(cx, |store, cx| store.close_chat_drawer(chat_id, cx));

        if result.is_ok()
            && let Some((was_focused, drawer_focus_handle)) = closing_focus
        {
            self.schedule_focus_composer_if_drawer_lost_focus(was_focused, drawer_focus_handle, cx);
        }

        result
    }

    fn schedule_focus_composer_if_drawer_lost_focus(
        &self,
        was_focused: bool,
        drawer_focus_handle: FocusHandle,
        cx: &mut Context<Self>,
    ) {
        let weak_self = cx.weak_entity();
        let window_handle = self.window_handle;

        cx.defer(move |cx| {
            let Some(this) = weak_self.upgrade() else {
                return;
            };

            let composer_focus_handle = {
                let view = this.read(cx);

                if !view.should_focus_composer(false, cx) {
                    return;
                }

                view.composer.read(cx).input_focus_handle(cx)
            };

            let _ = window_handle.update(cx, |_root, window, cx| {
                let should_refocus = was_focused
                    || drawer_focus_handle.contains_focused(window, cx)
                    || window.focused(cx).is_none();

                if should_refocus {
                    window.focus(&composer_focus_handle, cx);
                }
            });
        });
    }

    pub(super) fn handle_terminal_pane_event(
        &mut self,
        terminal_id: &TerminalId,
        event: &TerminalPaneEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            TerminalPaneEvent::TitleChanged(title) => {
                let title = title.clone();

                self.store.update(cx, |store, cx| {
                    store.update_terminal_osc_meta(terminal_id, Some(title), None, cx);
                });
            }
            TerminalPaneEvent::CwdChanged(cwd) => {
                let cwd = cwd.clone();

                self.store.update(cx, |store, cx| {
                    store.update_terminal_osc_meta(terminal_id, None, Some(cwd), cx);
                });
            }
            TerminalPaneEvent::BusyChanged(busy) => {
                let went_idle = self.store.update(cx, |store, cx| {
                    store.set_terminal_busy(terminal_id, *busy, cx)
                });

                if went_idle
                    && self
                        .last_slice
                        .active_chat_drawer
                        .as_ref()
                        .is_some_and(|drawer| &drawer.id == terminal_id)
                {
                    self.refresh_active_git_branch(cx);
                }
            }
            TerminalPaneEvent::Exited(code) => {
                let drawer_chat_id = (*code == Some(0))
                    .then(|| {
                        self.store
                            .read(cx)
                            .terminal_by_id(terminal_id)
                            .and_then(|term| term.drawer_chat_id().cloned())
                    })
                    .flatten();

                if let Some(chat_id) = drawer_chat_id {
                    let _ = self.close_chat_drawer_and_restore_focus(terminal_id, &chat_id, cx);

                    return;
                }

                self.store.update(cx, |store, cx| {
                    store.set_terminal_runtime_state(
                        terminal_id,
                        TerminalRuntimeState::Exited(*code),
                        None,
                        None,
                        cx,
                    );
                });
            }
            TerminalPaneEvent::OpenLink(LinkTarget::Url(url)) => {
                if let Some(local) = parse_file_uri_to_local_path(url) {
                    cx.open_with_system(&local_path_to_native_path_buf(&local));
                } else {
                    cx.open_url(url);
                }
            }
            TerminalPaneEvent::OpenLink(LinkTarget::WorkspaceFile { path, .. }) => {
                cx.open_with_system(path);
            }
            TerminalPaneEvent::CustomBlockAction {
                action_id,
                command,
                cwd,
                exit_code,
                output,
            } if action_id.as_ref() == super::super::terminal_panes::ASK_AGENT_BLOCK_ACTION_ID => {
                let markdown = format_terminal_context_for_agent(
                    command.as_deref(),
                    cwd.as_deref(),
                    *exit_code,
                    output,
                );

                let target_chat = self.store.read(cx).find_ask_agent_target_chat(terminal_id);

                if let Some(chat_id) = target_chat {
                    self.store.update(cx, |store, cx| {
                        store.select_chat(&chat_id, cx);
                    });

                    let composer = self.composer.clone();
                    let focus_handle = composer.read(cx).input_focus_handle(cx);
                    let window_handle = self.window_handle;

                    composer.update(cx, |composer, cx| {
                        composer.append_markdown(&markdown, None, cx);
                    });

                    cx.defer(move |cx| {
                        let _ = window_handle.update(cx, |_root, window, cx| {
                            window.notify_text_input_changed(&focus_handle);
                            window.focus(&focus_handle, cx);
                        });
                    });

                    let msg = tr!(cx, "terminal.ask_agent_inserted_toast");

                    self.overlays.toast_ok(msg, None, cx);
                } else {
                    cx.write_to_clipboard(ClipboardItem::new_string(markdown));

                    let msg = tr!(cx, "terminal.ask_agent_copied_toast");

                    self.overlays.toast_info(msg, None, cx);
                }
            }
            TerminalPaneEvent::CustomBlockAction { .. } => {}
            TerminalPaneEvent::ZoomIn => {
                let next = self
                    .store
                    .read(cx)
                    .preferences()
                    .terminal
                    .font_size
                    .saturating_add(1)
                    .min(24);

                self.store.update(cx, |store, cx| {
                    store.patch_terminal_preferences(
                        TerminalPreferencesPatch {
                            font_size: Some(next),
                            ..TerminalPreferencesPatch::default()
                        },
                        cx,
                    );
                });
            }
            TerminalPaneEvent::ZoomOut => {
                let next = self
                    .store
                    .read(cx)
                    .preferences()
                    .terminal
                    .font_size
                    .saturating_sub(1)
                    .max(10);

                self.store.update(cx, |store, cx| {
                    store.patch_terminal_preferences(
                        TerminalPreferencesPatch {
                            font_size: Some(next),
                            ..TerminalPreferencesPatch::default()
                        },
                        cx,
                    );
                });
            }
            TerminalPaneEvent::ZoomReset => {
                self.store.update(cx, |store, cx| {
                    store.patch_terminal_preferences(
                        TerminalPreferencesPatch {
                            font_size: Some(13),
                            ..TerminalPreferencesPatch::default()
                        },
                        cx,
                    );
                });
            }
            TerminalPaneEvent::DesktopNotification { title, body } => {
                let title = title.clone();
                let detail = (!body.is_empty()).then(|| SharedString::from(body.clone()));

                self.overlays.toast_info(title, detail, cx);
            }
            TerminalPaneEvent::Bell
            | TerminalPaneEvent::ProgressReport(_)
            | TerminalPaneEvent::ClearRequested => {}
        }
    }

    pub(super) fn request_close_hibernated_terminal(
        &mut self,
        terminal_id: TerminalId,
        display_title: String,
        cx: &mut Context<Self>,
    ) {
        let confirm_close = self.store.read(cx).preferences().confirm_before_close_tab;

        if confirm_close {
            self.overlays.update(cx, |overlays, cx| {
                overlays.confirm_close_terminal(terminal_id, display_title, false, cx);
            });

            return;
        }

        let result = self
            .store
            .update(cx, |store, cx| store.close_terminal_tab(&terminal_id, cx));

        if let Err(err) = result {
            self.overlays
                .toast_err("Close failed", Some(err.to_string().into()), cx);
        }
    }

    pub(super) fn render_active_terminal(
        &self,
        term: &TerminalSummary,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();

        if let Some(hosted) = self.hosted_terminals.get(&term.id) {
            return div()
                .debug_selector({
                    let id = term.id.clone();

                    move || format!("active-terminal-stage:{}", id.as_str())
                })
                .size_full()
                .overflow_hidden()
                .child(PaneSlot::fill(hosted.pane.clone()))
                .into_any_element();
        }

        if let Some(err) = self
            .terminal_pending
            .get(&term.id)
            .and_then(|p| p.spawn_error.as_ref())
        {
            let term_id = term.id.clone();
            let overlays = self.overlays.clone();

            return StatusPlaceholderCard::new(
                IconName::CircleAlert,
                tr!(cx, "terminal.spawn_failed"),
            )
            .icon_tone(UiTone::Danger)
            .subtitle(err.clone())
            .action(
                Button::new("terminal-retry-spawn", tr!(cx, "terminal.restart"))
                    .primary()
                    .icon(IconName::RotateCcw)
                    .on_click(move |_ev, _window, cx| {
                        overlays.update(cx, |overlays, cx| {
                            overlays.request_terminal_restart(term_id.clone(), cx);
                        });
                    }),
            )
            .into_any_element();
        }

        div()
            .flex()
            .items_center()
            .justify_center()
            .gap(px(8.0))
            .size_full()
            .text_size(px(13.0))
            .text_color(theme.fg_muted)
            .child(
                PromptCaretIndicator::new("terminal-spawning-caret")
                    .size(px(16.0))
                    .color(theme.fg_muted),
            )
            .child(tr!(cx, "terminal.spawning"))
            .into_any_element()
    }

    pub(super) fn render_hibernated_terminal(
        &self,
        term: &TerminalSummary,
        workspace: Option<&WorkspaceConfig>,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let term_id_resume = term.id.clone();
        let term_id_close = term.id.clone();
        let profiles = self.store.read(cx).merged_terminal_profiles();
        let fallback_title = tr!(cx, "terminal.default_title");
        let display_title = term.display_title(&profiles, &fallback_title);
        let title_for_close = display_title.clone();

        let profile_label =
            find_terminal_profile(&profiles, term.profile_id.as_deref()).map(|profile| {
                (
                    profile.name.clone(),
                    terminal_profile_icon(Some(profile.icon)),
                )
            });

        let icon = profile_label
            .as_ref()
            .map_or(IconName::Terminal, |(_, icon)| *icon);

        let store_resume = self.store.clone();
        let this_close = cx.entity().clone();

        self.render_hibernated_card(
            "hibernated-terminal-card",
            icon,
            tr!(cx, "terminal.hibernated_title"),
            SharedString::from(display_title),
            tr!(cx, "terminal.hibernated_subtitle"),
            profile_label.map(|(name, _)| name),
            workspace,
            "hibernated-terminal-resume-btn",
            None,
            tr!(cx, "terminal.resume"),
            move |_event, _window, cx| {
                store_resume.update(cx, |store, cx| store.resume_terminal(&term_id_resume, cx));
            },
            "hibernated-terminal-close-btn",
            None,
            tr!(cx, "terminal.close_tab"),
            move |_event, _window, cx| {
                let term_id = term_id_close.clone();
                let title = title_for_close.clone();

                this_close.update(cx, |this, cx| {
                    this.request_close_hibernated_terminal(term_id, title, cx);
                });
            },
            cx,
        )
    }
}
