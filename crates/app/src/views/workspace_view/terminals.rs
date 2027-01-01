//! Hosted terminal lifecycle, drawer synchronization, PTY spawning, and terminal views.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use gpui::{
    App, AppContext, ClipboardItem, Context, Entity, FocusHandle, Focusable, InteractiveElement,
    IntoElement, ParentElement, SharedString, Styled, Subscription, div,
};
use nmd_app_core::{LifecycleRequest, TabCloseScope, ToastMessage, WorkspaceTabRef};
use nmd_base::id::{ChatId, TerminalId, TerminalProfileId, WorkspaceId};
use nmd_i18n::tr;
use nmd_platform::capabilities::capabilities;
use nmd_protocol::terminal::{
    TERMINAL_FONT_SIZE_DEFAULT, TERMINAL_FONT_SIZE_MAX, TERMINAL_FONT_SIZE_MIN,
    TerminalPreferencesUpdate,
};
use nmd_storage::records::WorkspaceConfig;
use nmd_terminal::{
    LinkTarget, PtySize, SessionConfig, TerminalEventReceiver, TerminalSession,
    find_terminal_profile, format_terminal_context_for_agent,
};
use nmd_terminal_ui::{
    TerminalActionLabels, TerminalConfig, TerminalPane, TerminalPaneEvent, TerminalTheme,
    WakeReceiver, WakeSignal, create_wake_hook, render_terminal_spawning_placeholder,
    terminal_profile_icon,
};
use nmd_ui::{ActiveTheme, Button, IconName, PaneSlot, StatusPlaceholderCard, UiTone};

use crate::app_state::{AppState, TerminalRuntimeState, TerminalSummary, terminal_display_title};
use crate::views::TerminalControlCommand;
use crate::views::app_actions::{AppActions, emit_err_toast, open_target};
use crate::views::shell_overlays::OverlayToastExt;
use crate::views::terminal_panes::{
    ASK_AGENT_BLOCK_ACTION_ID, TerminalDrawerAction, build_terminal_action_labels,
    build_terminal_config, build_terminal_drawer_labels, build_terminal_header_state,
    build_terminal_theme,
};
use crate::views::workspace_view::WorkspaceView;
use crate::views::workspace_view::chat_session_host::focus_handle_deferred;
use crate::views::workspace_view::empty_states::HibernatedCardSpec;

pub(super) struct HostedTerminal {
    pub(super) pane: Entity<TerminalPane>,
    pub(super) profile_id: Option<TerminalProfileId>,
    pub(super) workspace_id: WorkspaceId,
    pub(super) _sub: Subscription,
}

fn workspace_root_for<'a>(store: &'a AppState, workspace_id: &WorkspaceId) -> Option<&'a str> {
    store
        .workspaces()
        .iter()
        .find(|ws| &ws.id == workspace_id)
        .map(|ws| ws.root_path.as_str())
}

impl WorkspaceView {
    pub(super) fn build_terminal_pane_setup(
        &self,
        workspace_id: &WorkspaceId,
        profile_id: Option<&TerminalProfileId>,
        cx: &App,
    ) -> (
        Option<String>,
        TerminalConfig,
        TerminalTheme,
        TerminalActionLabels,
    ) {
        let store = self.store.read(cx);
        let ws_root = workspace_root_for(store, workspace_id);
        let fallback_cwd = ws_root
            .filter(|root| !root.trim().is_empty())
            .map(str::to_string);

        (
            fallback_cwd,
            build_terminal_config(store, ws_root),
            build_terminal_theme(store, profile_id, cx.theme()),
            build_terminal_action_labels(cx),
        )
    }

    fn set_terminal_state(
        &self,
        terminal_id: &TerminalId,
        state: TerminalRuntimeState,
        cx: &mut App,
    ) {
        self.store.update(cx, |s, cx| {
            s.set_terminal_runtime_state(terminal_id, state, None, None, cx);
        });
    }

    fn drawer_chat_id_for(&self, terminal_id: &TerminalId, cx: &App) -> Option<ChatId> {
        self.store
            .read(cx)
            .terminal_by_id(terminal_id)
            .and_then(|term| term.drawer_chat_id().cloned())
    }

    pub(super) fn prune_hosted_terminals(&mut self, cx: &mut Context<Self>) -> bool {
        let store = self.store.read(cx);
        let terminals = store.terminals();
        let prev = self.hosted_terminals.len();
        let is_awake = |id: &TerminalId| terminals.iter().any(|t| &t.id == id && !t.hibernated);
        self.hosted_terminals.retain(|id, _| is_awake(id));
        self.pending_terminal_pastes.retain(|id, _| is_awake(id));

        self.hosted_terminals.len() != prev
    }

    pub(super) fn visible_terminal_summary(&self) -> Option<TerminalSummary> {
        self.last_slice
            .active_terminal
            .as_ref()
            .filter(|t| !t.hibernated)
            .or_else(|| self.active_open_drawer())
            .cloned()
    }

    pub(super) fn sync_active_terminals(&mut self, cx: &mut Context<Self>) {
        self.prune_hosted_terminals(cx);
        let visible_term = self.visible_terminal_summary();

        let active_tab_id = self
            .last_slice
            .active_terminal
            .as_ref()
            .filter(|t| !t.hibernated)
            .map(|t| t.id.clone());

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
        {
            self.spawn_terminal(term.clone(), cx);
        }

        self.sync_terminal_visibility(cx);
        self.sync_drawer_pane(cx);
    }

    pub(super) fn sync_terminal_visibility(&self, cx: &mut Context<Self>) {
        let visible_id = self.visible_terminal_summary().map(|t| t.id);
        for (id, hosted) in &self.hosted_terminals {
            let is_vis = self.window_runtime.window_visible && visible_id.as_ref() == Some(id);
            hosted.pane.update(cx, |p, cx| p.set_visible(is_vis, cx));
        }
    }

    pub(super) fn sync_drawer_pane(&self, cx: &mut Context<Self>) {
        if let Some(drawer) = self.active_open_drawer() {
            let fallback = tr!(cx, "terminal.default_title");
            let profiles = self.store.read(cx).merged_terminal_profiles();
            let title = SharedString::from(terminal_display_title(drawer, &profiles, &fallback));
            let icon =
                find_terminal_profile(&profiles, drawer.profile_id.as_deref()).map(|p| p.icon);
            let hosted_pane = self
                .hosted_terminals
                .get(&drawer.id)
                .map(|e| e.pane.clone());

            let spawn_error = drawer.spawn_error().map(str::to_string);
            let header = build_terminal_header_state(drawer, title, icon, cx);
            let labels = build_terminal_drawer_labels(cx);
            self.terminal_drawer_pane.update(cx, |p, cx| {
                p.sync(Some(header), labels, hosted_pane, spawn_error, cx);
            });

            return;
        }

        // Preserve the drawer visual while collapsing on the same chat so it slides out
        // cleanly instead of flashing blank; CollapsiblePane unmounts it once settled at 0px.
        let keep_during_collapse = self
            .last_slice
            .active_chat
            .as_ref()
            .is_some_and(|c| !c.hibernated)
            && self.animate_terminal_drawer
            && !cx.reduce_motion()
            && self
                .last_slice
                .active_chat_drawer
                .as_ref()
                .is_some_and(|d| !d.hibernated && self.hosted_terminals.contains_key(&d.id));

        if !keep_during_collapse {
            let labels = build_terminal_drawer_labels(cx);
            self.terminal_drawer_pane
                .update(cx, |p, cx| p.sync(None, labels, None, None, cx));
        }
    }

    pub(super) fn schedule_focus_terminal(&self, terminal_id: TerminalId, cx: &mut Context<Self>) {
        self.defer_focus_when(
            move |view, cx| {
                (!view.overlays.read(cx).has_blocking_modal())
                    .then(|| {
                        view.hosted_terminals
                            .get(&terminal_id)
                            .map(|h| h.pane.read(cx).focus_handle(cx))
                    })
                    .flatten()
            },
            |_, _| true,
            cx,
        );
    }

    pub(super) fn spawn_terminal(&mut self, summary: TerminalSummary, cx: &mut Context<Self>) {
        #[cfg(test)]
        if !self.allow_local_pty_spawn {
            return;
        }

        self.set_terminal_state(&summary.id, TerminalRuntimeState::Spawning, cx);

        let (workspace_root, config, term_theme, labels) =
            self.build_terminal_pane_setup(&summary.workspace_id, summary.profile_id.as_ref(), cx);

        let (registry, data_dir, profile, shell_integration) = {
            let store = self.store.read(cx);
            let bridge = store.runtime();
            let profiles = store.merged_terminal_profiles();

            (
                bridge.ensure_terminal_registry(cx),
                bridge.data_dir().map(PathBuf::from),
                find_terminal_profile(&profiles, summary.profile_id.as_deref()).cloned(),
                store.preferences().terminal.shell_integration,
            )
        };

        let shell_cmd = profile
            .as_ref()
            .map(|p| p.command.clone())
            .filter(|cmd| !cmd.trim().is_empty())
            .or_else(|| (!summary.shell.trim().is_empty()).then(|| summary.shell.clone()));

        let (wake_hook, wake_signal, wake_rx) = create_wake_hook();
        let token = registry.begin_spawn(&summary.id);

        let mut session_env: Vec<(String, String)> = profile.as_ref().map_or_else(Vec::new, |p| {
            p.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
        });

        if capabilities().is_macos && !session_env.iter().any(|(key, _)| key == "TERM_SESSION_ID") {
            session_env.push((
                "TERM_SESSION_ID".to_string(),
                summary.id.as_str().to_string(),
            ));
        }

        let session_config = SessionConfig {
            shell: shell_cmd,
            args: profile.as_ref().map_or_else(Vec::new, |p| p.args.clone()),
            cwd: (!summary.cwd.trim().is_empty()).then(|| summary.cwd.clone()),
            fallback_cwd: workspace_root,
            env: session_env,
            starting_title: profile.as_ref().map(|p| p.name.clone()),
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

        let (term_id, workspace_id, profile_id) =
            (summary.id, summary.workspace_id, summary.profile_id);
        let bg_id = term_id.clone();
        let bg_registry = Arc::clone(&registry);
        let bg_task = cx.background_spawn(async move {
            bg_registry.spawn_local_for(bg_id, token, session_config)
        });

        cx.spawn(async move |this, cx| {
            let result = bg_task.await;

            let _ = this.update(cx, |this, cx| {
                let still_valid = this
                    .store
                    .read(cx)
                    .terminal_by_id(&term_id)
                    .is_some_and(|t| !t.hibernated);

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
                    Ok(Some((session, _))) => session.shutdown(),
                    Ok(None) => {}
                    Err(err) => {
                        let msg = err.to_string();

                        this.set_terminal_state(
                            &term_id,
                            TerminalRuntimeState::SpawnFailed(msg.clone()),
                            cx,
                        );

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
        let frame = session.latest_frame();
        let grid = (frame.cols, frame.rows);

        // Register test-injected sessions so hibernation, diagnostics, and window close cover them.
        if let Some(registry) = self.store.read(cx).runtime().terminal_registry()
            && registry.get(&terminal_id).is_none()
        {
            registry.insert_session(terminal_id.clone(), session.clone());
        }

        let pane =
            cx.new(|cx| TerminalPane::new(session, events, wake, config, term_theme, labels, cx));
        let event_term_id = terminal_id.clone();
        let sub = cx.subscribe(&pane, move |this, _, event, cx| {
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

        let pending_cmd = self.pending_terminal_pastes.remove(&terminal_id);

        self.store.update(cx, |s, cx| {
            s.set_terminal_runtime_state(
                &terminal_id,
                TerminalRuntimeState::Running,
                Some(uses_conpty),
                Some(grid),
                cx,
            );
        });

        if let Some(cmd) = pending_cmd {
            pane.read(cx).paste_command_without_executing(&cmd);
        }

        self.sync_terminal_visibility(cx);
        self.sync_drawer_pane(cx);

        if self
            .visible_terminal_summary()
            .is_some_and(|t| t.id == terminal_id)
        {
            self.schedule_focus_terminal(terminal_id, cx);
        }

        cx.notify();

        pane
    }

    pub(crate) fn execute_terminal_control(
        &mut self,
        command: TerminalControlCommand,
        cx: &mut Context<Self>,
    ) {
        match command {
            TerminalControlCommand::Clear(id) => self.clear_terminal(&id, cx),
            TerminalControlCommand::Restart(id) => self.restart_terminal(&id, cx),
        }
    }

    pub(crate) fn clear_terminal(&mut self, terminal_id: &TerminalId, cx: &mut Context<Self>) {
        if let Some(hosted) = self.hosted_terminals.get(terminal_id) {
            hosted.pane.update(cx, |p, cx| p.clear_terminal(cx));
        }
    }

    pub(crate) fn restart_terminal(&mut self, terminal_id: &TerminalId, cx: &mut Context<Self>) {
        if let Some(registry) = self.store.read(cx).runtime().terminal_registry() {
            registry.remove_and_shutdown(terminal_id);
        }

        self.hosted_terminals.remove(terminal_id);
        self.set_terminal_state(terminal_id, TerminalRuntimeState::Dormant, cx);

        if let Some(summary) = self.store.read(cx).terminal_by_id(terminal_id).cloned()
            && !summary.hibernated
        {
            self.spawn_terminal(summary, cx);
        }

        self.sync_drawer_pane(cx);
        cx.notify();
    }

    pub(super) fn propagate_terminal_appearance(
        &self,
        include_config: bool,
        cx: &mut Context<Self>,
    ) {
        let updates: Vec<_> = {
            let store = self.store.read(cx);
            let ui_theme = cx.theme();

            self.hosted_terminals
                .values()
                .map(|h| {
                    let config = include_config.then(|| {
                        build_terminal_config(store, workspace_root_for(store, &h.workspace_id))
                    });
                    let theme = build_terminal_theme(store, h.profile_id.as_ref(), ui_theme);
                    (h.pane.clone(), config, theme)
                })
                .collect()
        };

        for (pane, config, theme) in updates {
            pane.update(cx, |p, cx| {
                if let Some(config) = config {
                    p.set_config(config, cx);
                }
                p.set_theme(theme, cx);
            });
        }
    }

    pub(super) fn propagate_terminal_labels(&self, cx: &mut Context<Self>) {
        let labels = build_terminal_action_labels(cx);

        let panes: Vec<_> = self
            .hosted_terminals
            .values()
            .map(|h| h.pane.clone())
            .collect();

        for pane in panes {
            let labels = labels.clone();
            pane.update(cx, |p, cx| p.set_labels(labels, cx));
        }
    }

    pub(super) fn handle_terminal_drawer_action(
        &mut self,
        action: &TerminalDrawerAction,
        cx: &mut Context<Self>,
    ) {
        match action {
            TerminalDrawerAction::Promote(term_id) => {
                let id = term_id.clone();

                if let Err(err) = self
                    .store
                    .update(cx, |s, cx| s.promote_terminal_drawer_to_tab(&id, cx))
                {
                    emit_err_toast(&self.overlays, ToastMessage::PromoteTerminalFailed, err, cx);
                }
            }
            TerminalDrawerAction::Clear(id) => self.clear_terminal(id, cx),
            TerminalDrawerAction::Restart(id) => self.restart_terminal(id, cx),
            TerminalDrawerAction::Minimize(id) => {
                if let Some(chat_id) = self.drawer_chat_id_for(id, cx) {
                    self.store
                        .update(cx, |s, cx| s.minimize_chat_drawer(&chat_id, cx));
                }
            }
            TerminalDrawerAction::Close(id) => {
                if let Some(chat_id) = self.drawer_chat_id_for(id, cx) {
                    let title = {
                        let store = self.store.read(cx);
                        let profiles = store.merged_terminal_profiles();
                        let fallback = tr!(cx, "terminal.default_title").to_string();

                        store
                            .terminal_by_id(id)
                            .map(|term| terminal_display_title(term, &profiles, &fallback))
                            .unwrap_or(fallback)
                    };

                    self.actions(cx)
                        .request_tab_close(TabCloseScope::ChatDrawer {
                            chat_id,
                            terminal_id: id.clone(),
                            title,
                        });
                }
            }
        }
    }

    pub(crate) fn close_chat_drawer_and_restore_focus(
        &mut self,
        terminal_id: &TerminalId,
        chat_id: &ChatId,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let closing_focus: Option<(bool, FocusHandle)> =
            (self.active_chat_id.as_ref() == Some(chat_id) && self.terminal_drawer_open)
                .then(|| {
                    self.hosted_terminals.get(terminal_id).map(|h| {
                        let p = h.pane.read(cx);
                        (p.is_focused(), p.focus_handle(cx))
                    })
                })
                .flatten();

        let result = self
            .store
            .update(cx, |s, cx| s.close_chat_drawer(chat_id, cx));

        if result.is_ok()
            && let Some((was_focused, drawer_handle)) = closing_focus
        {
            self.defer_focus_when(
                |view, cx| {
                    view.should_focus_composer(false, cx)
                        .then(|| view.composer.read(cx).input_focus_handle(cx))
                },
                move |window, cx| {
                    was_focused
                        || drawer_handle.contains_focused(window, cx)
                        || window.focused(cx).is_none()
                },
                cx,
            );
        }

        result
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
                self.store.update(cx, |s, cx| {
                    s.update_terminal_osc_meta(terminal_id, Some(title), None, cx)
                });
            }
            TerminalPaneEvent::CwdChanged(cwd) => {
                let cwd = cwd.clone();
                self.store.update(cx, |s, cx| {
                    s.update_terminal_osc_meta(terminal_id, None, Some(cwd), cx)
                });
            }
            TerminalPaneEvent::BusyChanged(busy) => {
                let went_idle = self
                    .store
                    .update(cx, |s, cx| s.set_terminal_busy(terminal_id, *busy, cx));

                if went_idle
                    && self
                        .last_slice
                        .active_chat_drawer
                        .as_ref()
                        .is_some_and(|d| &d.id == terminal_id)
                {
                    self.refresh_active_git_branch(cx);
                }
            }
            TerminalPaneEvent::Exited(code) => {
                if *code == Some(0)
                    && let Some(chat_id) = self.drawer_chat_id_for(terminal_id, cx)
                {
                    let _ = self.close_chat_drawer_and_restore_focus(terminal_id, &chat_id, cx);
                    return;
                }

                self.set_terminal_state(terminal_id, TerminalRuntimeState::Exited(*code), cx);
            }
            TerminalPaneEvent::OpenLink(LinkTarget::Url(url)) => {
                open_target(url, false, None, None, cx);
            }
            TerminalPaneEvent::OpenLink(LinkTarget::WorkspaceFile { path, .. }) => {
                let raw = path.to_string_lossy();
                open_target(raw.as_ref(), false, None, None, cx);
            }
            TerminalPaneEvent::CustomBlockAction {
                action_id,
                command,
                cwd,
                exit_code,
                output,
            } if action_id.as_ref() == ASK_AGENT_BLOCK_ACTION_ID => {
                let markdown = format_terminal_context_for_agent(
                    command.as_deref(),
                    cwd.as_deref(),
                    *exit_code,
                    output,
                );

                if let Some(chat_id) = self.store.read(cx).find_ask_agent_target_chat(terminal_id) {
                    self.store.update(cx, |s, cx| s.select_chat(&chat_id, cx));
                    let focus_handle = self.composer.read(cx).input_focus_handle(cx);
                    self.composer
                        .update(cx, |c, cx| c.append_markdown(&markdown, None, cx));
                    focus_handle_deferred(self.window_handle, focus_handle, true, cx);
                    let msg = tr!(cx, "terminal.ask_agent_inserted_toast");
                    self.overlays.toast_ok(msg, None, cx);
                } else {
                    cx.write_to_clipboard(ClipboardItem::new_string(markdown));
                    let msg = tr!(cx, "terminal.ask_agent_copied_toast");
                    self.overlays.toast_info(msg, None, cx);
                }
            }
            TerminalPaneEvent::ZoomIn
            | TerminalPaneEvent::ZoomOut
            | TerminalPaneEvent::ZoomReset => {
                let cur = self.store.read(cx).preferences().terminal.font_size;

                let next = match event {
                    TerminalPaneEvent::ZoomIn => cur.saturating_add(1).min(TERMINAL_FONT_SIZE_MAX),
                    TerminalPaneEvent::ZoomOut => cur.saturating_sub(1).max(TERMINAL_FONT_SIZE_MIN),
                    _ => TERMINAL_FONT_SIZE_DEFAULT,
                };

                self.store.update(cx, |s, cx| {
                    s.update_terminal_preferences(
                        TerminalPreferencesUpdate {
                            font_size: Some(next),
                            ..TerminalPreferencesUpdate::default()
                        },
                        cx,
                    );
                });
            }
            TerminalPaneEvent::DesktopNotification { title, body } => {
                let detail = (!body.is_empty()).then(|| SharedString::from(body.clone()));
                self.overlays.toast_info(title.clone(), detail, cx);
            }
            TerminalPaneEvent::CustomBlockAction { .. }
            | TerminalPaneEvent::Bell
            | TerminalPaneEvent::ProgressReport(_)
            | TerminalPaneEvent::ClearRequested => {}
        }
    }

    pub(super) fn render_active_terminal(
        &self,
        term: &TerminalSummary,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        if let Some(hosted) = self.hosted_terminals.get(&term.id) {
            let id = term.id.clone();

            return div()
                .debug_selector(move || format!("active-terminal-stage:{}", id.as_str()))
                .size_full()
                .overflow_hidden()
                .child(PaneSlot::fill(hosted.pane.clone()))
                .into_any_element();
        }

        if let Some(err) = term.spawn_error() {
            let (term_id, store, overlays, workspace) = (
                term.id.clone(),
                self.store.clone(),
                self.overlays.clone(),
                cx.entity(),
            );

            return StatusPlaceholderCard::new(
                IconName::CircleAlert,
                tr!(cx, "terminal.spawn_failed"),
            )
            .icon_tone(UiTone::Danger)
            .subtitle(err.to_string())
            .action(
                Button::new("terminal-retry-spawn", tr!(cx, "terminal.restart"))
                    .primary()
                    .icon(IconName::RotateCcw)
                    .on_click(move |_, _, cx| {
                        AppActions::with_workspace(&store, &overlays, &workspace, cx)
                            .restart_terminal(term_id.clone());
                    }),
            )
            .into_any_element();
        }

        render_terminal_spawning_placeholder(
            "terminal-spawning-caret",
            tr!(cx, "terminal.spawning"),
            cx.theme(),
        )
        .into_any_element()
    }

    pub(super) fn render_hibernated_terminal(
        &self,
        term: &TerminalSummary,
        workspace: Option<&WorkspaceConfig>,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let (term_id_resume, term_id_close) = (term.id.clone(), term.id.clone());
        let profiles = self.store.read(cx).merged_terminal_profiles();
        let fallback_title = tr!(cx, "terminal.default_title");
        let display_title = terminal_display_title(term, &profiles, &fallback_title);
        let title_for_close = display_title.clone();
        let profile_label = find_terminal_profile(&profiles, term.profile_id.as_deref())
            .map(|p| (p.name.clone(), terminal_profile_icon(Some(p.icon))));
        let icon = profile_label
            .as_ref()
            .map_or(IconName::Terminal, |(_, i)| *i);

        let (store_resume, overlays_resume, ws_resume, store_close, overlays_close, ws_close) = (
            self.store.clone(),
            self.overlays.clone(),
            cx.entity(),
            self.store.clone(),
            self.overlays.clone(),
            cx.entity(),
        );

        self.render_hibernated_card(
            HibernatedCardSpec {
                card_debug: "hibernated-terminal-card",
                icon,
                title: tr!(cx, "terminal.hibernated_title"),
                display_title: SharedString::from(display_title),
                subtitle: tr!(cx, "terminal.hibernated_subtitle"),
                primary_badge: profile_label.map(|(name, _)| name),
                workspace,
                resume_id: "hibernated-terminal-resume-btn",
                resume_debug: None,
                resume_label: tr!(cx, "terminal.resume"),
                close_id: "hibernated-terminal-close-btn",
                close_debug: None,
                close_label: tr!(cx, "terminal.close_tab"),
            },
            move |_, _, cx| {
                AppActions::with_workspace(&store_resume, &overlays_resume, &ws_resume, cx)
                    .request_lifecycle(
                        LifecycleRequest::ResumeTerminal {
                            terminal_id: term_id_resume.clone(),
                        },
                        None,
                    );
            },
            move |_, _, cx| {
                AppActions::with_workspace(&store_close, &overlays_close, &ws_close, cx)
                    .request_tab_close(TabCloseScope::Single {
                        tab: WorkspaceTabRef::Terminal(term_id_close.clone()),
                        title: title_for_close.clone(),
                    });
            },
        )
    }
}
