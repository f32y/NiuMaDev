//! Agent -> MCP settings panel supporting global and workspace-scoped MCP server CRUD,
//! live executable/endpoint verification, auto-discovery, and JSON config import.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use gpui::{
    AnyElement, App, AppContext, Context, Entity, Focusable, FontWeight, InteractiveElement,
    IntoElement, ParentElement, Render, SharedString, Styled, Subscription, Task, Window, div, px,
};
use nmd_base::id::{McpServerId, WorkspaceId};
use nmd_chat::provider_ops::{format_shell_args, parse_shell_args};
use nmd_chat::shared_mcp::{SharedMcpStatus, SharedMcpStatusType};
use nmd_chat::workspace::{
    DiscoveredExternalMcp, ExternalMcpSource, McpImportConflictStrategy, ParsedMcpImport,
    parse_mcp_config_json,
};
use nmd_i18n::tr;
use nmd_storage::mcp::{
    McpKeyValueEntry, McpManagedLaunch, McpServerApproval, McpServerConfig, McpServerScope,
    McpServerTransport, McpSharedIdleShutdown, McpTransportConfig, normalize_mcp_server_key,
};
use nmd_ui::{
    ActiveTheme, Badge, Button, Disableable, Icon, IconButton, IconName, OVERLAY_PRIORITY_DIALOG,
    Select, SelectAlign, SelectOption, SettingGroup, SettingRow, Spinner, TextAreaView,
    TextInputEvent, TextInputView, ToggleSwitch, UiSize, UiTone, tooltip_text,
};

use super::ShellOverlayState;
use super::settings_dialog::SettingsSection;
use super::settings_helpers::{
    OverlayToastExt, enum_segmented_control, inline_drawer_footer, observe_section_theme_and_locale,
};
use crate::app_runtime::{McpVerifyOutcome, now_ms};
use crate::app_state::AppState;

const MCP_SELECT_PRIORITY: usize = OVERLAY_PRIORITY_DIALOG + 5;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum McpScopeFilter {
    #[default]
    All,
    Global,
    Workspace(WorkspaceId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenMcpSelect {
    EditorWorkspace,
    ImportScope,
    IdleShutdown,
}

enum McpVerifyState {
    Verifying,
    Done(McpVerifyOutcome),
}

pub(crate) struct McpSettingsPanel {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    scope_filter: McpScopeFilter,
    open_select: Option<OpenMcpSelect>,
    verify_states: HashMap<McpServerId, McpVerifyState>,
    editor_open: bool,
    editing_id: Option<McpServerId>,
    editor_enabled: bool,
    editor_scope: McpServerScope,
    editor_workspace_id: Option<WorkspaceId>,
    editor_transport: McpServerTransport,
    editor_share_via_http: bool,
    editor_managed_launch: bool,
    editor_name_input: Entity<TextInputView>,
    editor_command_input: Entity<TextInputView>,
    editor_args_input: Entity<TextInputView>,
    editor_url_input: Entity<TextInputView>,
    editor_kv_input: Entity<TextAreaView>,
    editor_launch_env_input: Entity<TextAreaView>,
    editor_error: Option<SharedString>,
    import_open: bool,
    import_workspace_id: Option<WorkspaceId>,
    import_strategy: McpImportConflictStrategy,
    import_json_input: Entity<TextAreaView>,
    import_error: Option<SharedString>,
    import_parse_seq: u64,
    discovered: Vec<DiscoveredExternalMcp>,
    always_allowed: Arc<[McpServerApproval]>,
    shared_statuses: Arc<[SharedMcpStatus]>,
    _approvals_task: Task<()>,
    _shared_statuses_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl McpSettingsPanel {
    pub fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor_name_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder("filesystem")
        });

        let editor_command_input =
            cx.new(|cx| TextInputView::new(cx).rounded_rect().placeholder("npx"));

        let editor_args_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder("-y @modelcontextprotocol/server-filesystem /path")
        });

        let editor_url_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder("http://localhost:3000/mcp")
        });

        let editor_kv_input = cx.new(|cx| {
            TextAreaView::new(cx)
                .min_lines(3)
                .max_lines(6)
                .placeholder("KEY=value")
        });

        let editor_launch_env_input = cx.new(|cx| {
            TextAreaView::new(cx)
                .min_lines(2)
                .max_lines(5)
                .placeholder("KEY=value")
        });

        let import_json_input = cx.new(|cx| {
            TextAreaView::new(cx)
                .min_lines(5)
                .max_lines(10)
                .placeholder(r#"{ "mcpServers": { "name": { "command": "npx", "args": [] } } }"#)
        });

        let mut subscriptions: Vec<Subscription> = [
            &editor_name_input,
            &editor_command_input,
            &editor_args_input,
            &editor_url_input,
        ]
        .into_iter()
        .map(|input| {
            cx.subscribe(input, |this, _input, event, cx| {
                if matches!(event, TextInputEvent::Escape) {
                    this.dismiss_active_submodal(cx);
                }
            })
        })
        .collect();

        let mut last_data_revision = store.read(cx).settings_revision();

        subscriptions.push(cx.observe(&store, move |this, store, cx| {
            if !this
                .overlays
                .read(cx)
                .is_settings_section_active(super::settings_dialog::SettingsSection::Mcp)
            {
                return;
            }

            let data_rev = store.read(cx).settings_revision();

            if data_rev == last_data_revision {
                return;
            }

            last_data_revision = data_rev;

            cx.notify();
        }));

        subscriptions.extend(observe_section_theme_and_locale(
            &overlays,
            SettingsSection::Mcp,
            cx,
        ));

        let (always_allowed, mut approvals_rx, shared_statuses, mut shared_statuses_rx) = {
            let runtime = store.read(cx).runtime();

            (
                runtime.always_allowed_mcp_servers(),
                runtime.subscribe_mcp_approvals(),
                runtime.shared_mcp_statuses(),
                runtime.subscribe_shared_mcp_statuses(),
            )
        };

        let approvals_task = cx.spawn(async move |this, cx| {
            while approvals_rx.changed().await.is_ok() {
                let next = Arc::clone(&*approvals_rx.borrow_and_update());

                let keep_going = this
                    .update(cx, |this, cx| {
                        let changed = this.always_allowed.as_ref() != next.as_ref();

                        if changed {
                            this.always_allowed = next;

                            if this.overlays.read(cx).is_settings_section_active(
                                super::settings_dialog::SettingsSection::Mcp,
                            ) {
                                cx.notify();
                            }
                        }
                    })
                    .is_ok();

                if !keep_going {
                    break;
                }
            }
        });

        let shared_statuses_task = cx.spawn(async move |this, cx| {
            while shared_statuses_rx.changed().await.is_ok() {
                let next = Arc::clone(&*shared_statuses_rx.borrow_and_update());

                let keep_going = this
                    .update(cx, |this, cx| {
                        let changed = this.shared_statuses.as_ref() != next.as_ref();

                        if changed {
                            this.shared_statuses = next;

                            if this.overlays.read(cx).is_settings_section_active(
                                super::settings_dialog::SettingsSection::Mcp,
                            ) {
                                cx.notify();
                            }
                        }
                    })
                    .is_ok();

                if !keep_going {
                    break;
                }
            }
        });

        Self {
            store,
            overlays,
            scope_filter: McpScopeFilter::All,
            open_select: None,
            verify_states: HashMap::new(),
            editor_open: false,
            editing_id: None,
            editor_enabled: true,
            editor_scope: McpServerScope::Global,
            editor_workspace_id: None,
            editor_transport: McpServerTransport::Stdio,
            editor_share_via_http: false,
            editor_managed_launch: false,
            editor_name_input,
            editor_command_input,
            editor_args_input,
            editor_url_input,
            editor_kv_input,
            editor_launch_env_input,
            editor_error: None,
            import_open: false,
            import_workspace_id: None,
            import_strategy: McpImportConflictStrategy::Overwrite,
            import_json_input,
            import_error: None,
            import_parse_seq: 0,
            discovered: Vec::new(),
            always_allowed,
            shared_statuses,
            _approvals_task: approvals_task,
            _shared_statuses_task: shared_statuses_task,
            _subscriptions: subscriptions,
        }
    }

    pub fn on_activated(&mut self, cx: &mut Context<Self>) {
        let (latest_approvals, latest_statuses) = {
            let runtime = self.store.read(cx).runtime();

            (
                runtime.always_allowed_mcp_servers(),
                runtime.shared_mcp_statuses(),
            )
        };

        let mut changed = false;

        if self.always_allowed.as_ref() != latest_approvals.as_ref() {
            self.always_allowed = latest_approvals;
            changed = true;
        }

        if self.shared_statuses.as_ref() != latest_statuses.as_ref() {
            self.shared_statuses = latest_statuses;
            changed = true;
        }

        if changed {
            cx.notify();
        }

        self.refresh_discovered(cx);
    }

    pub fn close_transient_popovers(&mut self, cx: &mut Context<Self>) {
        if self.open_select.is_some() {
            self.open_select = None;

            cx.notify();
        }
    }

    pub fn has_active_submodal(&self) -> bool {
        self.open_select.is_some() || self.editor_open || self.import_open
    }

    pub fn dismiss_active_submodal(&mut self, cx: &mut Context<Self>) -> bool {
        if self.open_select.take().is_some() {
            cx.notify();

            return true;
        }

        if self.editor_open {
            self.editor_open = false;
            self.editor_error = None;

            cx.notify();

            return true;
        }

        if self.import_open {
            self.import_open = false;
            self.import_error = None;

            cx.notify();

            return true;
        }

        false
    }

    #[cfg(test)]
    pub(crate) fn is_editor_open_for_test(&self) -> bool {
        self.editor_open
    }

    fn refresh_discovered(&mut self, cx: &mut Context<Self>) {
        let (active_ws, bridge) = {
            let store = self.store.read(cx);

            (store.active_workspace().cloned(), store.runtime().clone())
        };

        let weak = cx.weak_entity();

        bridge.discover_external_mcp(active_ws, cx, move |discovered, cx| {
            let _ = weak.update(cx, |this, cx| {
                this.discovered = discovered;

                cx.notify();
            });
        });
    }

    fn open_editor(
        &mut self,
        server: Option<&McpServerConfig>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.import_open = false;
        self.open_select = None;
        self.editor_open = true;
        self.editor_error = None;

        let (name, cmd, args, url, kv, launch_env) = if let Some(server) = server {
            self.editing_id = Some(server.id.clone());
            self.editor_enabled = server.enabled;
            self.editor_scope = server.scope;

            self.editor_workspace_id = server
                .workspace_id
                .clone()
                .or_else(|| self.store.read(cx).active_workspace_id().cloned());

            self.editor_transport = server.transport.kind();

            match &server.transport {
                McpTransportConfig::Stdio {
                    command,
                    args,
                    env,
                    share_via_http,
                } => {
                    self.editor_share_via_http = *share_via_http;
                    self.editor_managed_launch = false;

                    (
                        server.name.clone(),
                        command.clone(),
                        format_shell_args(args),
                        String::new(),
                        format_kv_lines(env, '='),
                        String::new(),
                    )
                }
                McpTransportConfig::Http {
                    url,
                    headers,
                    launch,
                }
                | McpTransportConfig::Sse {
                    url,
                    headers,
                    launch,
                } => {
                    self.editor_share_via_http = false;
                    self.editor_managed_launch = launch.is_some();

                    let (launch_cmd, launch_args, launch_env_str) = match launch {
                        Some(l) => (
                            l.command.clone(),
                            format_shell_args(&l.args),
                            format_kv_lines(&l.env, '='),
                        ),
                        None => (String::new(), String::new(), String::new()),
                    };

                    (
                        server.name.clone(),
                        launch_cmd,
                        launch_args,
                        url.clone(),
                        format_kv_lines(headers, ':'),
                        launch_env_str,
                    )
                }
            }
        } else {
            let (scope, default_ws) = match &self.scope_filter {
                McpScopeFilter::Workspace(ws_id) => {
                    (McpServerScope::Workspace, Some(ws_id.clone()))
                }
                _ => (
                    McpServerScope::Global,
                    self.store.read(cx).active_workspace_id().cloned(),
                ),
            };

            self.editing_id = None;
            self.editor_enabled = true;
            self.editor_scope = scope;
            self.editor_workspace_id = default_ws;
            self.editor_transport = McpServerTransport::Stdio;
            self.editor_share_via_http = false;
            self.editor_managed_launch = false;

            (
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
            )
        };

        self.editor_name_input
            .update(cx, |i, cx| i.set_value(name, cx));

        self.editor_command_input
            .update(cx, |i, cx| i.set_value(cmd, cx));

        self.editor_args_input
            .update(cx, |i, cx| i.set_value(args, cx));

        self.editor_url_input
            .update(cx, |i, cx| i.set_value(url, cx));

        self.editor_kv_input
            .update(cx, |i, cx| i.set_text_and_emit(kv, None, cx));

        self.editor_launch_env_input
            .update(cx, |i, cx| i.set_text_and_emit(launch_env, None, cx));

        let focus_handle = self.editor_name_input.read(cx).focus_handle(cx);

        window.focus(&focus_handle, cx);

        cx.notify();
    }

    fn save_editor(&mut self, cx: &mut Context<Self>) {
        let name = self.editor_name_input.read(cx).text().trim().to_string();

        let build_managed_launch = |cx: &Context<Self>| -> Option<McpManagedLaunch> {
            if !self.editor_managed_launch {
                return None;
            }

            let command = self.editor_command_input.read(cx).text().trim().to_string();
            let args = parse_shell_args(self.editor_args_input.read(cx).text());
            let env = parse_kv_lines(self.editor_launch_env_input.read(cx).text(), false);

            Some(McpManagedLaunch { command, args, env })
        };

        let transport = match self.editor_transport {
            McpServerTransport::Stdio => {
                let command = self.editor_command_input.read(cx).text().trim().to_string();

                let args = parse_shell_args(self.editor_args_input.read(cx).text());
                let env = parse_kv_lines(self.editor_kv_input.read(cx).text(), false);

                McpTransportConfig::Stdio {
                    command,
                    args,
                    env,
                    share_via_http: self.editor_share_via_http,
                }
            }
            McpServerTransport::Http => {
                let url = self.editor_url_input.read(cx).text().trim().to_string();
                let headers = parse_kv_lines(self.editor_kv_input.read(cx).text(), true);
                let launch = build_managed_launch(cx);

                McpTransportConfig::Http {
                    url,
                    headers,
                    launch,
                }
            }
            McpServerTransport::Sse => {
                let url = self.editor_url_input.read(cx).text().trim().to_string();
                let headers = parse_kv_lines(self.editor_kv_input.read(cx).text(), true);
                let launch = build_managed_launch(cx);

                McpTransportConfig::Sse {
                    url,
                    headers,
                    launch,
                }
            }
        };

        let server = McpServerConfig {
            id: self
                .editing_id
                .clone()
                .unwrap_or_else(|| McpServerId::from(String::new())),
            name,
            scope: self.editor_scope,
            workspace_id: if self.editor_scope == McpServerScope::Workspace {
                self.editor_workspace_id.clone()
            } else {
                None
            },
            enabled: self.editor_enabled,
            updated_at_ms: now_ms(),
            transport,
        };

        let res = self
            .store
            .update(cx, |store, cx| store.save_mcp_server(server, cx));

        match res {
            Ok(saved) => {
                self.verify_states.remove(&saved.id);

                self.editor_open = false;
                self.editor_error = None;

                let title = tr!(cx, "mcp.saved_toast", name = saved.name.as_str());

                self.overlays.toast_ok(title, None, cx);

                cx.notify();
            }
            Err(err) => {
                self.editor_error = Some(SharedString::from(err.to_string()));

                cx.notify();
            }
        }
    }

    fn verify_server(&mut self, server: McpServerConfig, cx: &mut Context<Self>) {
        let server_id = server.id.clone();

        if matches!(
            self.verify_states.get(&server_id),
            Some(McpVerifyState::Verifying)
        ) {
            return;
        }

        self.verify_states
            .insert(server_id.clone(), McpVerifyState::Verifying);

        let bridge = self.store.read(cx).runtime().clone();
        let weak = cx.weak_entity();

        bridge.verify_mcp_server(server, cx, move |outcome, cx| {
            let _ = weak.update(cx, |this, cx| {
                this.verify_states
                    .insert(server_id, McpVerifyState::Done(outcome));

                cx.notify();
            });
        });

        cx.notify();
    }

    fn resolve_server_cwd(&self, server: &McpServerConfig, cx: &Context<Self>) -> Option<PathBuf> {
        if server.scope != McpServerScope::Workspace {
            return None;
        }

        let ws_id = server.workspace_id.as_ref()?;

        self.store
            .read(cx)
            .workspaces()
            .iter()
            .find(|ws| &ws.id == ws_id)
            .map(|ws| PathBuf::from(&ws.root_path))
    }

    fn start_or_restart_shared_server(
        &mut self,
        server: McpServerConfig,
        restart: bool,
        cx: &mut Context<Self>,
    ) {
        let cwd = self.resolve_server_cwd(&server, cx);
        let name = server.name.clone();
        let runtime = self.store.read(cx).runtime().clone();

        if restart {
            let fut = runtime.restart_shared_mcp_server(server, cwd, cx);

            cx.spawn(async move |this, cx| {
                let res = fut.await;

                let _ = this.update(cx, |this, cx| match res {
                    Ok(_) => {
                        let title = tr!(cx, "mcp.started_toast", name = name.as_str());

                        this.overlays.toast_ok(title, None, cx);
                    }
                    Err(err) => {
                        let title = tr!(cx, "mcp.start_failed_toast", name = name.as_str());

                        this.overlays.toast_err(
                            title,
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    }
                });
            })
            .detach();
        } else {
            let fut = runtime.start_shared_mcp_server(server, cwd, cx);

            cx.spawn(async move |this, cx| {
                let res = fut.await;

                let _ = this.update(cx, |this, cx| match res {
                    Ok(_) => {
                        let title = tr!(cx, "mcp.started_toast", name = name.as_str());

                        this.overlays.toast_ok(title, None, cx);
                    }
                    Err(err) => {
                        let title = tr!(cx, "mcp.start_failed_toast", name = name.as_str());

                        this.overlays.toast_err(
                            title,
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    }
                });
            })
            .detach();
        }
    }

    fn stop_shared_server(
        &mut self,
        server_id: McpServerId,
        server_name: String,
        cx: &mut Context<Self>,
    ) {
        let fut = self
            .store
            .read(cx)
            .runtime()
            .stop_shared_mcp_server(server_id, cx);

        cx.spawn(async move |this, cx| {
            fut.await;

            let _ = this.update(cx, |this, cx| {
                let title = tr!(cx, "mcp.stopped_toast", name = server_name.as_str());

                this.overlays.toast_info(title, None, cx);
            });
        })
        .detach();
    }

    fn apply_import(
        &mut self,
        incoming: ParsedMcpImport,
        close_drawer: bool,
        cx: &mut Context<Self>,
    ) {
        let strategy = self.import_strategy;

        let task = self.store.update(cx, |store, cx| {
            store.import_mcp_servers(incoming, strategy, cx)
        });

        cx.spawn(async move |this, cx| {
            let res = task.await;

            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(report) => {
                        if close_drawer {
                            this.import_error = None;
                            this.import_open = false;

                            this.import_json_input
                                .update(cx, |i, cx| i.set_text_and_emit("", None, cx));
                        }

                        let title = tr!(
                            cx,
                            "mcp.import_summary",
                            imported = report.imported_count,
                            updated = report.updated_count,
                            skipped = report.skipped_count
                        );

                        this.overlays.toast_ok(title, None, cx);
                    }
                    Err(err) => {
                        this.import_error = Some(SharedString::from(err.to_string()));
                    }
                }

                cx.notify();
            });
        })
        .detach();
    }

    fn import_discovered(&mut self, source: DiscoveredExternalMcp, cx: &mut Context<Self>) {
        self.apply_import(
            ParsedMcpImport {
                servers: source.servers,
                warnings: source.warnings,
            },
            false,
            cx,
        );
    }

    fn import_pasted_json(&mut self, cx: &mut Context<Self>) {
        let raw = self.import_json_input.read(cx).text().to_string();

        let (scope, workspace_id) = match &self.import_workspace_id {
            Some(ws_id) => (McpServerScope::Workspace, Some(ws_id.clone())),
            None => (McpServerScope::Global, None),
        };

        self.import_parse_seq = self.import_parse_seq.wrapping_add(1);

        let seq = self.import_parse_seq;
        let now = now_ms();

        cx.spawn(async move |this, cx| {
            let parsed = cx
                .background_spawn(
                    async move { parse_mcp_config_json(&raw, scope, workspace_id, now) },
                )
                .await;

            let _ = this.update(cx, |this, cx| {
                if this.import_parse_seq != seq {
                    return;
                }

                match parsed {
                    Ok(parsed) => this.apply_import(parsed, true, cx),
                    Err(err) => {
                        this.import_error = Some(SharedString::from(err.user_message()));

                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn render_editor_card(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let workspaces = self.store.read(cx).workspaces().to_vec();
        let entity_scope = cx.entity().downgrade();
        let entity_transport = cx.entity().downgrade();

        let title = if self.editing_id.is_some() {
            tr!(cx, "mcp.edit_server")
        } else {
            tr!(cx, "mcp.add_server")
        };

        let mut group = SettingGroup::new()
            .title(title)
            .row(
                SettingRow::new(tr!(cx, "mcp.field_name"))
                    .control(div().w(px(240.0)).child(self.editor_name_input.clone())),
            )
            .row(
                SettingRow::new(tr!(cx, "mcp.field_scope")).control(enum_segmented_control(
                    "mcp-editor-scope",
                    &[
                        (McpServerScope::Global, tr!(cx, "mcp.scope_global")),
                        (McpServerScope::Workspace, tr!(cx, "mcp.scope_workspace")),
                    ],
                    self.editor_scope,
                    move |scope, _window, cx| {
                        let _ = entity_scope.update(cx, |this, cx| {
                            this.editor_scope = scope;

                            if scope == McpServerScope::Workspace
                                && this.editor_workspace_id.is_none()
                            {
                                this.editor_workspace_id = this
                                    .store
                                    .read(cx)
                                    .workspaces()
                                    .first()
                                    .map(|ws| ws.id.clone());
                            }

                            cx.notify();
                        });
                    },
                )),
            );

        if self.editor_scope == McpServerScope::Workspace {
            let ws_ids: Vec<WorkspaceId> = workspaces.iter().map(|ws| ws.id.clone()).collect();

            let ws_options: Vec<SelectOption> = workspaces
                .iter()
                .map(|ws| SelectOption::new(ws.name.clone()))
                .collect();

            let selected_ws = self
                .editor_workspace_id
                .as_ref()
                .and_then(|id| ws_ids.iter().position(|candidate| candidate == id))
                .unwrap_or(0);

            if !ws_options.is_empty() {
                group = group.row(
                    SettingRow::new(tr!(cx, "mcp.field_workspace")).control(
                        Select::new(
                            "mcp-editor-workspace-select",
                            ws_options,
                            selected_ws,
                            self.open_select == Some(OpenMcpSelect::EditorWorkspace),
                        )
                        .align(SelectAlign::Right)
                        .min_width(px(180.0))
                        .priority(MCP_SELECT_PRIORITY)
                        .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
                            let next = open.then_some(OpenMcpSelect::EditorWorkspace);

                            if this.open_select != next {
                                this.open_select = next;

                                cx.notify();
                            }
                        }))
                        .on_select(cx.listener(
                            move |this, &idx: &usize, _window, _cx| {
                                this.editor_workspace_id = ws_ids.get(idx).cloned();
                            },
                        )),
                    ),
                );
            }
        }

        group = group.row(SettingRow::new(tr!(cx, "mcp.field_transport")).control(
            enum_segmented_control(
                "mcp-editor-transport",
                &[
                    (McpServerTransport::Stdio, SharedString::new_static("Stdio")),
                    (McpServerTransport::Http, SharedString::new_static("HTTP")),
                    (McpServerTransport::Sse, SharedString::new_static("SSE")),
                ],
                self.editor_transport,
                move |transport, _window, cx| {
                    let _ = entity_transport.update(cx, |this, cx| {
                        this.editor_transport = transport;

                        cx.notify();
                    });
                },
            ),
        ));

        match self.editor_transport {
            McpServerTransport::Stdio => {
                group = group
                    .row(
                        SettingRow::new(tr!(cx, "mcp.field_command"))
                            .control(div().w(px(280.0)).child(self.editor_command_input.clone())),
                    )
                    .row(
                        SettingRow::new(tr!(cx, "mcp.field_args"))
                            .description(tr!(cx, "mcp.field_args_desc"))
                            .stacked()
                            .control(self.editor_args_input.clone()),
                    )
                    .row(
                        SettingRow::new(tr!(cx, "mcp.field_env"))
                            .description(tr!(cx, "mcp.field_env_desc"))
                            .stacked()
                            .control(self.editor_kv_input.clone()),
                    )
                    .row(
                        SettingRow::new(tr!(cx, "mcp.field_share_via_http"))
                            .description(tr!(cx, "mcp.field_share_via_http_desc"))
                            .control(
                                ToggleSwitch::new(
                                    "mcp-editor-share-http",
                                    self.editor_share_via_http,
                                )
                                .on_toggle(cx.listener(
                                    |this, &checked: &bool, _window, cx| {
                                        if this.editor_share_via_http != checked {
                                            this.editor_share_via_http = checked;

                                            cx.notify();
                                        }
                                    },
                                )),
                            ),
                    );
            }
            McpServerTransport::Http | McpServerTransport::Sse => {
                group = group
                    .row(
                        SettingRow::new(tr!(cx, "mcp.field_url"))
                            .stacked()
                            .control(self.editor_url_input.clone()),
                    )
                    .row(
                        SettingRow::new(tr!(cx, "mcp.field_headers"))
                            .description(tr!(cx, "mcp.field_headers_desc"))
                            .stacked()
                            .control(self.editor_kv_input.clone()),
                    )
                    .row(
                        SettingRow::new(tr!(cx, "mcp.field_managed_launch"))
                            .description(tr!(cx, "mcp.field_managed_launch_desc"))
                            .control(
                                ToggleSwitch::new(
                                    "mcp-editor-managed-launch",
                                    self.editor_managed_launch,
                                )
                                .on_toggle(cx.listener(
                                    |this, &checked: &bool, _window, cx| {
                                        if this.editor_managed_launch != checked {
                                            this.editor_managed_launch = checked;

                                            cx.notify();
                                        }
                                    },
                                )),
                            ),
                    );

                if self.editor_managed_launch {
                    group = group
                        .row(
                            SettingRow::new(tr!(cx, "mcp.field_launch_command")).control(
                                div().w(px(280.0)).child(self.editor_command_input.clone()),
                            ),
                        )
                        .row(
                            SettingRow::new(tr!(cx, "mcp.field_launch_args"))
                                .description(tr!(cx, "mcp.field_args_desc"))
                                .stacked()
                                .control(self.editor_args_input.clone()),
                        )
                        .row(
                            SettingRow::new(tr!(cx, "mcp.field_launch_env"))
                                .description(tr!(cx, "mcp.field_env_desc"))
                                .stacked()
                                .control(self.editor_launch_env_input.clone()),
                        );
                }
            }
        }

        let footer = div().px(px(16.0)).py(px(10.0)).child(inline_drawer_footer(
            self.editor_error.as_deref(),
            "mcp-editor-cancel",
            tr!(cx, "common.cancel"),
            cx.listener(|this, _event, _window, cx| {
                this.editor_open = false;
                this.editor_error = None;

                cx.notify();
            }),
            "mcp-editor-save",
            tr!(cx, "common.save"),
            false,
            cx.listener(|this, _event, _window, cx| this.save_editor(cx)),
            theme,
        ));

        group.row(footer).into_any_element()
    }

    fn render_import_card(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let workspaces = self.store.read(cx).workspaces().to_vec();

        let mut scope_ids: Vec<Option<WorkspaceId>> = vec![None];

        let mut scope_options: Vec<SelectOption> =
            vec![SelectOption::new(tr!(cx, "mcp.scope_global"))];

        for ws in &workspaces {
            scope_ids.push(Some(ws.id.clone()));
            scope_options.push(SelectOption::new(ws.name.clone()));
        }

        let selected_scope = scope_ids
            .iter()
            .position(|candidate| candidate == &self.import_workspace_id)
            .unwrap_or(0);

        let entity_strategy = cx.entity().downgrade();

        let mut discovered_col = div().flex().flex_col().gap(px(6.0));

        if self.discovered.is_empty() {
            discovered_col = discovered_col.child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "mcp.discovered_empty")),
            );
        } else {
            for (idx, item) in self.discovered.iter().enumerate() {
                let item_clone = item.clone();
                let source_label = discovered_source_label(item.source);
                let count = item.servers.len();

                discovered_col = discovered_col.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_frame)
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .min_w_0()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(
                                            div()
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(theme.fg_primary)
                                                .child(source_label),
                                        )
                                        .child(
                                            Badge::new(format!("{count}")).tone(UiTone::Neutral),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(theme.fg_muted)
                                        .truncate()
                                        .child(item.path.display().to_string()),
                                ),
                        )
                        .child(
                            Button::new(("mcp-import-discovered", idx), tr!(cx, "common.import"))
                                .size(UiSize::Xs)
                                .secondary()
                                .on_click(cx.listener(move |this, _event, _window, cx| {
                                    this.import_discovered(item_clone.clone(), cx);
                                })),
                        ),
                );
            }
        }

        let json_footer = div().pt(px(6.0)).child(inline_drawer_footer(
            self.import_error.as_deref(),
            "mcp-import-close",
            tr!(cx, "common.cancel"),
            cx.listener(|this, _event, _window, cx| {
                this.import_open = false;
                this.import_error = None;

                cx.notify();
            }),
            "mcp-import-json-submit",
            tr!(cx, "mcp.import_json_action"),
            false,
            cx.listener(|this, _event, _window, cx| this.import_pasted_json(cx)),
            theme,
        ));

        SettingGroup::new()
            .title(tr!(cx, "mcp.import_title"))
            .row(
                SettingRow::new(tr!(cx, "mcp.conflict_strategy")).control(enum_segmented_control(
                    "mcp-import-strategy",
                    &[
                        (
                            McpImportConflictStrategy::Overwrite,
                            tr!(cx, "mcp.strategy_overwrite"),
                        ),
                        (
                            McpImportConflictStrategy::Skip,
                            tr!(cx, "mcp.strategy_skip"),
                        ),
                    ],
                    self.import_strategy,
                    move |strategy, _window, cx| {
                        let _ = entity_strategy.update(cx, |this, cx| {
                            this.import_strategy = strategy;

                            cx.notify();
                        });
                    },
                )),
            )
            .row(
                SettingRow::new(tr!(cx, "mcp.discovered_configs"))
                    .stacked()
                    .header_action(
                        IconButton::new("mcp-refresh-discovered", IconName::RefreshCw)
                            .size(UiSize::Xs)
                            .ghost()
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.refresh_discovered(cx);
                            })),
                    )
                    .control(discovered_col),
            )
            .row(
                SettingRow::new(tr!(cx, "mcp.paste_json"))
                    .stacked()
                    .header_action(
                        Select::new(
                            "mcp-import-scope-select",
                            scope_options,
                            selected_scope,
                            self.open_select == Some(OpenMcpSelect::ImportScope),
                        )
                        .align(SelectAlign::Right)
                        .min_width(px(150.0))
                        .priority(MCP_SELECT_PRIORITY)
                        .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
                            let next = open.then_some(OpenMcpSelect::ImportScope);

                            if this.open_select != next {
                                this.open_select = next;

                                cx.notify();
                            }
                        }))
                        .on_select(cx.listener(
                            move |this, &idx: &usize, _window, _cx| {
                                this.import_workspace_id = scope_ids.get(idx).cloned().flatten();
                            },
                        )),
                    )
                    .control(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(self.import_json_input.clone())
                            .child(json_footer),
                    ),
            )
            .into_any_element()
    }

    fn render_always_allowed_section(
        &self,
        approvals: &[McpServerApproval],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();

        let mut heading_row = div().flex().items_center().gap(px(6.0)).child(
            div()
                .text_size(px(13.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_primary)
                .child(tr!(cx, "mcp.approvals_title")),
        );

        if !approvals.is_empty() {
            heading_row =
                heading_row.child(Badge::new(approvals.len().to_string()).tone(UiTone::Ok));
        }

        let mut section_header = div()
            .flex()
            .items_center()
            .justify_between()
            .flex_wrap()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .min_w_0()
                    .flex_1()
                    .child(heading_row)
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "mcp.approvals_desc")),
                    ),
            );

        if !approvals.is_empty() {
            section_header = section_header.child(
                div()
                    .debug_selector(|| "mcp-approvals-clear-all".to_string())
                    .child(
                        Button::new(
                            "mcp-approvals-clear-all",
                            tr!(cx, "mcp.approvals_clear_all"),
                        )
                        .size(UiSize::Xs)
                        .ghost()
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                let clear_fut = this
                                    .store
                                    .read(cx)
                                    .runtime()
                                    .clear_all_mcp_server_approvals(cx);

                                cx.spawn(async move |this, cx| {
                                    let res = clear_fut.await;

                                    if matches!(res, Ok(true)) {
                                        let _ = this.update(cx, |this, cx| {
                                            let title = tr!(cx, "mcp.approvals_cleared_toast");

                                            this.overlays.toast_info(title, None, cx);

                                            cx.notify();
                                        });
                                    }
                                })
                                .detach();
                            },
                        )),
                    ),
            );
        }

        let mut group = SettingGroup::new();

        if approvals.is_empty() {
            group = group.row(
                div()
                    .px(px(16.0))
                    .py(px(12.0))
                    .text_size(px(12.5))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "mcp.approvals_empty")),
            );
        } else {
            for (idx, entry) in approvals.iter().enumerate() {
                let server_name = entry.server_name.clone();
                let dbg_server = entry.server_name.clone();

                group = group.row(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .px(px(16.0))
                        .py(px(10.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .min_w_0()
                                .flex_1()
                                .child(Icon::new(IconName::Shield).size(px(14.0)).color(theme.ok))
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.fg_primary)
                                        .truncate()
                                        .child(entry.server_name.clone()),
                                )
                                .child(Badge::new(tr!(cx, "mcp.approvals_badge")).tone(UiTone::Ok)),
                        )
                        .child(
                            div()
                                .debug_selector(move || format!("mcp-approval-revoke:{dbg_server}"))
                                .flex_shrink_0()
                                .child(
                                    Button::new(
                                        ("mcp-approval-revoke", idx),
                                        tr!(cx, "mcp.approvals_revoke"),
                                    )
                                    .size(UiSize::Xs)
                                    .secondary()
                                    .on_click(cx.listener(
                                        move |this, _event, _window, cx| {
                                            let revoke_fut = this
                                                .store
                                                .read(cx)
                                                .runtime()
                                                .revoke_mcp_server_approval(&server_name, cx);

                                            let server_name = server_name.clone();

                                            cx.spawn(async move |this, cx| {
                                                let res = revoke_fut.await;

                                                if matches!(res, Ok(true)) {
                                                    let _ = this.update(cx, |this, cx| {
                                                        let title = tr!(
                                                            cx,
                                                            "mcp.approval_revoked_toast",
                                                            name = server_name.as_str()
                                                        );

                                                        this.overlays.toast_info(title, None, cx);

                                                        cx.notify();
                                                    });
                                                }
                                            })
                                            .detach();
                                        },
                                    )),
                                ),
                        ),
                );
            }
        }

        div()
            .debug_selector(|| "mcp-approvals-section".to_string())
            .flex()
            .flex_col()
            .gap(px(8.0))
            .pt(px(6.0))
            .child(section_header)
            .child(group)
            .into_any_element()
    }
}

impl Render for McpSettingsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        let (servers, workspaces, idle_shutdown) = {
            let store = self.store.read(cx);

            (
                store.mcp_servers().to_vec(),
                store.workspaces().to_vec(),
                store.preferences().mcp_shared_idle_shutdown,
            )
        };

        let always_allowed = Arc::clone(&self.always_allowed);
        let shared_statuses = Arc::clone(&self.shared_statuses);

        let global_count = servers
            .iter()
            .filter(|s| s.scope == McpServerScope::Global)
            .count();

        let mut filter_items: Vec<(gpui::ElementId, String, McpScopeFilter)> = vec![
            (
                "mcp-filter-all".into(),
                format!("{} ({})", tr!(cx, "mcp.filter_all"), servers.len()),
                McpScopeFilter::All,
            ),
            (
                "mcp-filter-global".into(),
                format!("{} ({global_count})", tr!(cx, "mcp.scope_global")),
                McpScopeFilter::Global,
            ),
        ];

        for (ws_idx, ws) in workspaces.iter().enumerate() {
            let ws_count = servers
                .iter()
                .filter(|s| {
                    s.scope == McpServerScope::Workspace && s.workspace_id.as_ref() == Some(&ws.id)
                })
                .count();

            filter_items.push((
                ("mcp-filter-ws", ws_idx).into(),
                format!("{} ({ws_count})", ws.name),
                McpScopeFilter::Workspace(ws.id.clone()),
            ));
        }

        let mut scope_pills = div().flex().items_center().flex_wrap().gap(px(6.0));

        for (btn_id, label, filter) in filter_items {
            let btn = Button::new(btn_id, label).size(UiSize::Xs);

            let btn = if self.scope_filter == filter {
                btn.primary()
            } else {
                btn.secondary()
            };

            scope_pills =
                scope_pills.child(btn.on_click(cx.listener(move |this, _event, _window, cx| {
                    if this.scope_filter != filter {
                        this.scope_filter = filter.clone();

                        cx.notify();
                    }
                })));
        }

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .flex_wrap()
            .gap(px(10.0))
            .child(scope_pills)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        Button::new("mcp-open-import", tr!(cx, "mcp.import_button"))
                            .size(UiSize::Sm)
                            .secondary()
                            .icon(IconName::FolderOpen)
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.editor_open = false;
                                this.import_open = !this.import_open;
                                this.import_error = None;

                                if this.import_open {
                                    this.refresh_discovered(cx);
                                } else {
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Button::new("mcp-add-server", tr!(cx, "mcp.add_server"))
                            .debug_selector(|| "mcp-add-server".to_string())
                            .size(UiSize::Sm)
                            .primary()
                            .icon(IconName::Plus)
                            .on_click(cx.listener(|this, _event, window, cx| {
                                this.open_editor(None, window, cx);
                            })),
                    ),
            );

        let idle_options: Vec<SelectOption> = McpSharedIdleShutdown::ALL
            .iter()
            .map(|policy| SelectOption::new(idle_shutdown_label(*policy, cx)))
            .collect();

        let selected_idle_idx = McpSharedIdleShutdown::ALL
            .iter()
            .position(|policy| *policy == idle_shutdown)
            .unwrap_or(1);

        let idle_group = SettingGroup::new().row(
            SettingRow::new(tr!(cx, "mcp.idle_shutdown_label"))
                .description(tr!(cx, "mcp.idle_shutdown_desc"))
                .control(
                    Select::new(
                        "mcp-idle-shutdown-select",
                        idle_options,
                        selected_idle_idx,
                        self.open_select == Some(OpenMcpSelect::IdleShutdown),
                    )
                    .align(SelectAlign::Right)
                    .min_width(px(150.0))
                    .priority(MCP_SELECT_PRIORITY)
                    .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
                        let next = open.then_some(OpenMcpSelect::IdleShutdown);

                        if this.open_select != next {
                            this.open_select = next;

                            cx.notify();
                        }
                    }))
                    .on_select(cx.listener(
                        |this, &idx: &usize, _window, cx| {
                            this.open_select = None;

                            if let Some(&policy) = McpSharedIdleShutdown::ALL.get(idx) {
                                this.store.update(cx, |store, cx| {
                                    store.set_mcp_shared_idle_shutdown(policy, cx);
                                });
                            }

                            cx.notify();
                        },
                    )),
                ),
        );

        let mut col = div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(header)
            .child(idle_group);

        if self.editor_open {
            col = col.child(self.render_editor_card(cx));
        }

        if self.import_open {
            col = col.child(self.render_import_card(cx));
        }

        let filtered: Vec<McpServerConfig> = servers
            .into_iter()
            .filter(|server| match &self.scope_filter {
                McpScopeFilter::All => true,
                McpScopeFilter::Global => server.scope == McpServerScope::Global,
                McpScopeFilter::Workspace(ws_id) => {
                    server.scope == McpServerScope::Workspace
                        && server.workspace_id.as_ref() == Some(ws_id)
                }
            })
            .collect();

        if filtered.is_empty() {
            col = col.child(
                div()
                    .py(px(28.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(px(13.0))
                    .text_color(theme.fg_muted)
                    .child(
                        Icon::new(IconName::Wrench)
                            .size(px(20.0))
                            .color(theme.fg_muted),
                    )
                    .child(tr!(cx, "mcp.empty")),
            );

            return col.child(self.render_always_allowed_section(&always_allowed, cx));
        }

        let mut list_group = SettingGroup::new();

        for (idx, server) in filtered.into_iter().enumerate() {
            let server_id = server.id.clone();

            let (is_verifying, verify_outcome) = match self.verify_states.get(&server_id) {
                Some(McpVerifyState::Verifying) => (true, None),
                Some(McpVerifyState::Done(outcome)) => (false, Some(outcome)),
                None => (false, None),
            };

            let transport_label = match server.transport.kind() {
                McpServerTransport::Stdio => "Stdio",
                McpServerTransport::Http => "HTTP",
                McpServerTransport::Sse => "SSE",
            };

            let scope_label = match server.scope {
                McpServerScope::Global => tr!(cx, "mcp.scope_global").to_string(),
                McpServerScope::Workspace => server
                    .workspace_id
                    .as_ref()
                    .and_then(|id| workspaces.iter().find(|ws| &ws.id == id))
                    .map(|ws| ws.name.clone())
                    .unwrap_or_else(|| tr!(cx, "mcp.scope_workspace").to_string()),
            };

            let is_managed_or_shared = server.transport.is_managed_or_shared();

            let runtime_status = shared_statuses
                .iter()
                .find(|entry| entry.server_id == server_id);

            let summary = match &server.transport {
                McpTransportConfig::Stdio {
                    command,
                    args,
                    share_via_http,
                    ..
                } => {
                    let cmd_summary = if args.is_empty() {
                        command.clone()
                    } else {
                        format!("{command} {}", args.join(" "))
                    };

                    if *share_via_http
                        && let Some(url) = runtime_status.and_then(|st| st.endpoint_url.as_deref())
                    {
                        format!("{url} · {cmd_summary}")
                    } else {
                        cmd_summary
                    }
                }
                McpTransportConfig::Http { url, launch, .. }
                | McpTransportConfig::Sse { url, launch, .. } => {
                    let display_url = runtime_status
                        .and_then(|st| st.endpoint_url.as_deref())
                        .unwrap_or(url.as_str());

                    if let Some(l) = launch {
                        let launch_cmd = if l.args.is_empty() {
                            l.command.clone()
                        } else {
                            format!("{} {}", l.command, l.args.join(" "))
                        };

                        format!("{display_url} · {launch_cmd}")
                    } else {
                        display_url.to_string()
                    }
                }
            };

            let is_always_allowed = normalize_mcp_server_key(&server.name).is_some_and(|key| {
                always_allowed.iter().any(|entry| {
                    normalize_mcp_server_key(&entry.server_name).as_deref() == Some(&key)
                })
            });

            let mut title_row = div()
                .flex()
                .items_center()
                .flex_wrap()
                .gap(px(6.0))
                .child(
                    div()
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.fg_primary)
                        .child(server.name.clone()),
                )
                .child(Badge::new(transport_label).tone(UiTone::Neutral))
                .child(Badge::new(scope_label).tone(UiTone::Accent));

            if is_managed_or_shared {
                let mode_badge = match &server.transport {
                    McpTransportConfig::Stdio {
                        share_via_http: true,
                        ..
                    } => tr!(cx, "mcp.badge_shared_http"),
                    _ => tr!(cx, "mcp.badge_hosted"),
                };

                title_row = title_row.child(Badge::new(mode_badge).tone(UiTone::Accent));

                match runtime_status.map(|st| st.state) {
                    Some(SharedMcpStatusType::Starting) => {
                        title_row = title_row
                            .child(Spinner::new().size(px(12.0)).color(theme.accent))
                            .child(
                                Badge::new(tr!(cx, "mcp.runtime_starting")).tone(UiTone::Neutral),
                            );
                    }
                    Some(SharedMcpStatusType::Running) => {
                        let count = runtime_status.map_or(0, |st| st.active_sessions);

                        let label = if count > 0 {
                            tr!(cx, "mcp.runtime_running_sessions", count = count)
                        } else {
                            tr!(cx, "mcp.runtime_running")
                        };

                        title_row = title_row.child(Badge::new(label).tone(UiTone::Ok));
                    }
                    Some(SharedMcpStatusType::ExternalRunning) => {
                        title_row = title_row
                            .child(Badge::new(tr!(cx, "mcp.runtime_external")).tone(UiTone::Ok));
                    }
                    Some(SharedMcpStatusType::Failed) => {
                        title_row = title_row
                            .child(Badge::new(tr!(cx, "mcp.runtime_failed")).tone(UiTone::Danger));
                    }
                    Some(SharedMcpStatusType::Stopped) | None => {
                        title_row = title_row.child(
                            Badge::new(tr!(cx, "mcp.runtime_stopped")).tone(UiTone::Neutral),
                        );
                    }
                }
            }

            if is_always_allowed {
                title_row =
                    title_row.child(Badge::new(tr!(cx, "mcp.approvals_badge")).tone(UiTone::Ok));
            }

            if is_verifying {
                title_row = title_row.child(Spinner::new().size(px(12.0)).color(theme.accent));
            } else if let Some(outcome) = verify_outcome {
                let badge = if outcome.ok {
                    Badge::new(format!(
                        "{} ({} ms)",
                        tr!(cx, "mcp.status_ok"),
                        outcome.latency_ms
                    ))
                    .tone(UiTone::Ok)
                } else {
                    Badge::new(tr!(cx, "mcp.status_failed")).tone(UiTone::Danger)
                };

                title_row = title_row.child(badge);
            }

            let mut left = div()
                .flex()
                .flex_col()
                .min_w_0()
                .flex_1()
                .gap(px(3.0))
                .child(title_row)
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.fg_muted)
                        .truncate()
                        .child(summary),
                );

            if let Some(st) = runtime_status
                && st.state == SharedMcpStatusType::Failed
                && let Some(ref detail) = st.detail
            {
                left = left.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme.danger)
                        .truncate()
                        .child(detail.clone()),
                );
            } else if let Some(outcome) = verify_outcome
                && !outcome.ok
            {
                left = left.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme.danger)
                        .truncate()
                        .child(outcome.detail.clone()),
                );
            }

            let server_for_verify = server.clone();
            let server_for_edit = server.clone();
            let server_for_start = server.clone();
            let server_for_restart = server.clone();
            let id_for_stop = server_id.clone();
            let name_for_stop = server.name.clone();
            let id_for_toggle = server_id.clone();
            let id_for_delete = server_id;
            let name_for_delete = server.name.clone();
            let store_toggle = self.store.clone();

            let mut right = div().flex().items_center().gap(px(6.0)).flex_shrink_0();

            if is_managed_or_shared {
                match runtime_status.map(|st| st.state) {
                    Some(SharedMcpStatusType::Running | SharedMcpStatusType::ExternalRunning) => {
                        right = right
                            .child(
                                IconButton::new(("mcp-shared-restart", idx), IconName::RefreshCw)
                                    .size(UiSize::Xs)
                                    .ghost()
                                    .tooltip(tooltip_text(tr!(cx, "mcp.action_restart")))
                                    .on_click(cx.listener(move |this, _event, _window, cx| {
                                        this.start_or_restart_shared_server(
                                            server_for_restart.clone(),
                                            true,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                IconButton::new(("mcp-shared-stop", idx), IconName::Square)
                                    .size(UiSize::Xs)
                                    .ghost()
                                    .tooltip(tooltip_text(tr!(cx, "mcp.action_stop")))
                                    .on_click(cx.listener(move |this, _event, _window, cx| {
                                        this.stop_shared_server(
                                            id_for_stop.clone(),
                                            name_for_stop.clone(),
                                            cx,
                                        );
                                    })),
                            );
                    }
                    Some(SharedMcpStatusType::Starting) => {}
                    Some(SharedMcpStatusType::Stopped | SharedMcpStatusType::Failed) | None => {
                        right = right.child(
                            IconButton::new(("mcp-shared-start", idx), IconName::Play)
                                .size(UiSize::Xs)
                                .ghost()
                                .disabled(!server.enabled)
                                .tooltip(tooltip_text(tr!(cx, "mcp.action_start")))
                                .on_click(cx.listener(move |this, _event, _window, cx| {
                                    this.start_or_restart_shared_server(
                                        server_for_start.clone(),
                                        false,
                                        cx,
                                    );
                                })),
                        );
                    }
                }
            }

            let right = right
                .child(
                    Button::new(("mcp-verify", idx), tr!(cx, "mcp.verify"))
                        .size(UiSize::Xs)
                        .secondary()
                        .disabled(is_verifying)
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            this.verify_server(server_for_verify.clone(), cx);
                        })),
                )
                .child(
                    IconButton::new(("mcp-edit", idx), IconName::Pencil)
                        .size(UiSize::Xs)
                        .ghost()
                        .on_click(cx.listener(move |this, _event, window, cx| {
                            this.open_editor(Some(&server_for_edit), window, cx);
                        })),
                )
                .child(
                    IconButton::new(("mcp-delete", idx), IconName::Trash)
                        .size(UiSize::Xs)
                        .ghost()
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            let res = this.store.update(cx, |store, cx| {
                                store.delete_mcp_server(&id_for_delete, cx)
                            });

                            if res.is_ok() {
                                this.verify_states.remove(&id_for_delete);

                                let title =
                                    tr!(cx, "mcp.deleted_toast", name = name_for_delete.as_str());

                                this.overlays.toast_info(title, None, cx);
                            }
                        })),
                )
                .child(
                    ToggleSwitch::new(("mcp-toggle", idx), server.enabled).on_toggle(
                        move |&checked, _window, cx| {
                            let _ = store_toggle.update(cx, |store, cx| {
                                store.toggle_mcp_server_enabled(&id_for_toggle, checked, cx)
                            });
                        },
                    ),
                );

            list_group = list_group.row(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .px(px(16.0))
                    .py(px(12.0))
                    .child(left)
                    .child(right),
            );
        }

        col.child(list_group)
            .child(self.render_always_allowed_section(&always_allowed, cx))
    }
}

fn idle_shutdown_label(policy: McpSharedIdleShutdown, cx: &App) -> SharedString {
    match policy {
        McpSharedIdleShutdown::Immediate => tr!(cx, "mcp.idle_shutdown_immediate"),
        McpSharedIdleShutdown::FiveMinutes => tr!(cx, "mcp.idle_shutdown_5m"),
        McpSharedIdleShutdown::TenMinutes => tr!(cx, "mcp.idle_shutdown_10m"),
        McpSharedIdleShutdown::Never => tr!(cx, "mcp.idle_shutdown_never"),
    }
}

fn discovered_source_label(source: ExternalMcpSource) -> &'static str {
    match source {
        ExternalMcpSource::ClaudeGlobal => "Claude Code (~/.claude.json)",
        ExternalMcpSource::WorkspaceMcpJson => "Workspace (.mcp.json)",
        ExternalMcpSource::CursorGlobal => "Cursor (~/.cursor/mcp.json)",
        ExternalMcpSource::CursorWorkspace => "Cursor (.cursor/mcp.json)",
        ExternalMcpSource::CodexGlobal => "Codex (~/.codex/config.toml)",
        ExternalMcpSource::CodexWorkspace => "Codex (.codex/config.toml)",
        ExternalMcpSource::CustomJson => "Custom JSON",
    }
}

fn parse_kv_lines(raw: &str, allow_colon: bool) -> Vec<McpKeyValueEntry> {
    let mut entries = Vec::new();

    for line in raw.lines() {
        let trimmed = line.trim();

        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let split = if allow_colon {
            trimmed.split_once(':').or_else(|| trimmed.split_once('='))
        } else {
            trimmed.split_once('=')
        };

        if let Some((key, value)) = split {
            let name = key.trim();

            if !name.is_empty() {
                entries.push(McpKeyValueEntry {
                    name: name.to_string(),
                    value: value.trim().to_string(),
                });
            }
        }
    }

    entries
}

fn format_kv_lines(entries: &[McpKeyValueEntry], sep: char) -> String {
    entries
        .iter()
        .map(|entry| {
            if sep == ':' {
                format!("{}: {}", entry.name, entry.value)
            } else {
                format!("{}={}", entry.name, entry.value)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}
