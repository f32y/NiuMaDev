//! Agent -> MCP settings panel supporting global and workspace-scoped MCP server CRUD,
//! live executable/endpoint verification, auto-discovery, and JSON config import.

use std::collections::{HashMap, HashSet};
use std::mem;

use gpui::{
    AnyElement, AppContext, Context, Entity, Focusable, FontWeight, InteractiveElement,
    IntoElement, ParentElement, Render, SharedString, Styled, Subscription, Window, div, px,
};
use nmd_protocol::id::{McpServerId, WorkspaceId};
use nmd_protocol::mcp::{
    McpKeyValueEntry, McpServerApproval, McpServerConfig, McpServerScope, McpServerTransport,
    McpTransportConfig, normalize_mcp_server_key,
};
use nmd_runtime::workspace::{
    DiscoveredExternalMcp, ExternalMcpSource, McpImportConflictStrategy, ParsedMcpImport,
    parse_mcp_config_json,
};
use nmd_ui::{
    ActiveTheme, Badge, Button, Disableable, Icon, IconButton, IconName, OVERLAY_PRIORITY_DIALOG,
    SegmentOption, SegmentedControl, Select, SelectAlign, SelectOption, SettingGroup, SettingRow,
    Spinner, TextAreaView, TextInputEvent, TextInputView, Theme, ToastTone, ToggleSwitch, UiLocale,
    UiSize, UiTone, tr,
};

use super::ShellOverlayState;
use crate::app_store::AppStore;
use crate::runtime_bridge::{McpVerifyOutcome, now_ms};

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
}

pub(crate) struct McpSettingsPanel {
    store: Entity<AppStore>,
    overlays: Entity<ShellOverlayState>,
    scope_filter: McpScopeFilter,
    open_select: Option<OpenMcpSelect>,
    verifying_ids: HashSet<McpServerId>,
    verify_results: HashMap<McpServerId, McpVerifyOutcome>,
    editor_open: bool,
    editing_id: Option<McpServerId>,
    editor_enabled: bool,
    editor_scope: McpServerScope,
    editor_workspace_id: Option<WorkspaceId>,
    editor_transport: McpServerTransport,
    editor_name_input: Entity<TextInputView>,
    editor_command_input: Entity<TextInputView>,
    editor_args_input: Entity<TextInputView>,
    editor_url_input: Entity<TextInputView>,
    editor_kv_input: Entity<TextAreaView>,
    editor_error: Option<SharedString>,
    import_open: bool,
    import_workspace_id: Option<WorkspaceId>,
    import_strategy: McpImportConflictStrategy,
    import_json_input: Entity<TextAreaView>,
    import_error: Option<SharedString>,
    discovered: Vec<DiscoveredExternalMcp>,
    _subscriptions: Vec<Subscription>,
}

impl McpSettingsPanel {
    pub fn new(
        store: Entity<AppStore>,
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

        let import_json_input = cx.new(|cx| {
            TextAreaView::new(cx)
                .min_lines(5)
                .max_lines(10)
                .placeholder(r#"{ "mcpServers": { "name": { "command": "npx", "args": [] } } }"#)
        });

        let name_esc_sub = cx.subscribe(&editor_name_input, |this, _input, event, cx| {
            if matches!(event, TextInputEvent::Escape) {
                this.dismiss_active_submodal(cx);
            }
        });

        let cmd_esc_sub = cx.subscribe(&editor_command_input, |this, _input, event, cx| {
            if matches!(event, TextInputEvent::Escape) {
                this.dismiss_active_submodal(cx);
            }
        });

        let args_esc_sub = cx.subscribe(&editor_args_input, |this, _input, event, cx| {
            if matches!(event, TextInputEvent::Escape) {
                this.dismiss_active_submodal(cx);
            }
        });

        let url_esc_sub = cx.subscribe(&editor_url_input, |this, _input, event, cx| {
            if matches!(event, TextInputEvent::Escape) {
                this.dismiss_active_submodal(cx);
            }
        });

        let store_sub = cx.observe(&store, |_this, _store, cx| cx.notify());
        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

        Self {
            store,
            overlays,
            scope_filter: McpScopeFilter::All,
            open_select: None,
            verifying_ids: HashSet::new(),
            verify_results: HashMap::new(),
            editor_open: false,
            editing_id: None,
            editor_enabled: true,
            editor_scope: McpServerScope::Global,
            editor_workspace_id: None,
            editor_transport: McpServerTransport::Stdio,
            editor_name_input,
            editor_command_input,
            editor_args_input,
            editor_url_input,
            editor_kv_input,
            editor_error: None,
            import_open: false,
            import_workspace_id: None,
            import_strategy: McpImportConflictStrategy::Overwrite,
            import_json_input,
            import_error: None,
            discovered: Vec::new(),
            _subscriptions: vec![
                name_esc_sub,
                cmd_esc_sub,
                args_esc_sub,
                url_esc_sub,
                store_sub,
                theme_sub,
                locale_sub,
            ],
        }
    }

    pub fn on_activated(&mut self, cx: &mut Context<Self>) {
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
        let store = self.store.read(cx);
        let active_ws = store.active_workspace().cloned();
        let bridge = store.bridge().clone();

        self.discovered = bridge.discover_external_mcp(active_ws.as_ref());

        cx.notify();
    }

    fn open_add_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let default_ws = match &self.scope_filter {
            McpScopeFilter::Workspace(ws_id) => Some(ws_id.clone()),
            _ => self.store.read(cx).active_workspace_id().cloned(),
        };

        let scope = if matches!(self.scope_filter, McpScopeFilter::Workspace(_)) {
            McpServerScope::Workspace
        } else {
            McpServerScope::Global
        };

        self.import_open = false;
        self.open_select = None;
        self.editor_open = true;
        self.editing_id = None;
        self.editor_enabled = true;
        self.editor_scope = scope;
        self.editor_workspace_id = default_ws;
        self.editor_transport = McpServerTransport::Stdio;
        self.editor_error = None;

        self.editor_name_input
            .update(cx, |i, cx| i.set_value("", cx));

        self.editor_command_input
            .update(cx, |i, cx| i.set_value("", cx));

        self.editor_args_input
            .update(cx, |i, cx| i.set_value("", cx));

        self.editor_url_input
            .update(cx, |i, cx| i.set_value("", cx));

        self.editor_kv_input
            .update(cx, |i, cx| i.set_text_and_emit("", None, cx));

        let focus_handle = self.editor_name_input.read(cx).focus_handle(cx);

        window.focus(&focus_handle, cx);

        cx.notify();
    }

    fn open_edit_editor(
        &mut self,
        server: &McpServerConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.import_open = false;
        self.open_select = None;
        self.editor_open = true;
        self.editing_id = Some(server.id.clone());
        self.editor_enabled = server.enabled;
        self.editor_scope = server.scope;

        self.editor_workspace_id = server
            .workspace_id
            .clone()
            .or_else(|| self.store.read(cx).active_workspace_id().cloned());

        self.editor_transport = server.transport.kind();
        self.editor_error = None;

        self.editor_name_input
            .update(cx, |i, cx| i.set_value(server.name.clone(), cx));

        match &server.transport {
            McpTransportConfig::Stdio { command, args, env } => {
                self.editor_command_input
                    .update(cx, |i, cx| i.set_value(command.clone(), cx));

                self.editor_args_input
                    .update(cx, |i, cx| i.set_value(format_shell_args(args), cx));

                self.editor_url_input
                    .update(cx, |i, cx| i.set_value("", cx));

                self.editor_kv_input.update(cx, |i, cx| {
                    i.set_text_and_emit(format_kv_lines(env, '='), None, cx)
                });
            }
            McpTransportConfig::Http { url, headers }
            | McpTransportConfig::Sse { url, headers } => {
                self.editor_command_input
                    .update(cx, |i, cx| i.set_value("", cx));

                self.editor_args_input
                    .update(cx, |i, cx| i.set_value("", cx));

                self.editor_url_input
                    .update(cx, |i, cx| i.set_value(url.clone(), cx));

                self.editor_kv_input.update(cx, |i, cx| {
                    i.set_text_and_emit(format_kv_lines(headers, ':'), None, cx)
                });
            }
        }

        let focus_handle = self.editor_name_input.read(cx).focus_handle(cx);

        window.focus(&focus_handle, cx);

        cx.notify();
    }

    fn save_editor(&mut self, cx: &mut Context<Self>) {
        let name = self.editor_name_input.read(cx).text().trim().to_string();

        let transport = match self.editor_transport {
            McpServerTransport::Stdio => {
                let command = self.editor_command_input.read(cx).text().trim().to_string();

                let args = parse_shell_args(self.editor_args_input.read(cx).text());
                let env = parse_kv_lines(self.editor_kv_input.read(cx).text(), false);

                McpTransportConfig::Stdio { command, args, env }
            }
            McpServerTransport::Http => {
                let url = self.editor_url_input.read(cx).text().trim().to_string();
                let headers = parse_kv_lines(self.editor_kv_input.read(cx).text(), true);

                McpTransportConfig::Http { url, headers }
            }
            McpServerTransport::Sse => {
                let url = self.editor_url_input.read(cx).text().trim().to_string();
                let headers = parse_kv_lines(self.editor_kv_input.read(cx).text(), true);

                McpTransportConfig::Sse { url, headers }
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
                self.verify_results.remove(&saved.id);

                self.editor_open = false;
                self.editor_error = None;

                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Success,
                        tr!(cx, "mcp.saved_toast", name = saved.name.as_str()),
                        None,
                        cx,
                    );
                });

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

        if self.verifying_ids.contains(&server_id) {
            return;
        }

        self.verifying_ids.insert(server_id.clone());

        let bridge = self.store.read(cx).bridge().clone();
        let weak = cx.weak_entity();

        bridge.verify_mcp_server(server, cx, move |outcome, cx| {
            let _ = weak.update(cx, |this, cx| {
                this.verifying_ids.remove(&server_id);
                this.verify_results.insert(server_id, outcome);

                cx.notify();
            });
        });

        cx.notify();
    }

    fn import_discovered(&mut self, source: DiscoveredExternalMcp, cx: &mut Context<Self>) {
        let incoming = ParsedMcpImport {
            servers: source.servers,
            warnings: source.warnings,
        };

        let strategy = self.import_strategy;

        let res = self.store.update(cx, |store, cx| {
            store.import_mcp_servers(incoming, strategy, cx)
        });

        match res {
            Ok(report) => {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Success,
                        tr!(
                            cx,
                            "mcp.import_summary",
                            imported = report.imported_count,
                            updated = report.updated_count,
                            skipped = report.skipped_count
                        ),
                        None,
                        cx,
                    );
                });

                cx.notify();
            }
            Err(err) => {
                self.import_error = Some(SharedString::from(err.to_string()));

                cx.notify();
            }
        }
    }

    fn import_pasted_json(&mut self, cx: &mut Context<Self>) {
        let raw = self.import_json_input.read(cx).text().to_string();

        let (scope, workspace_id) = match &self.import_workspace_id {
            Some(ws_id) => (McpServerScope::Workspace, Some(ws_id.clone())),
            None => (McpServerScope::Global, None),
        };

        let parsed = match parse_mcp_config_json(&raw, scope, workspace_id, now_ms()) {
            Ok(parsed) => parsed,
            Err(err) => {
                self.import_error = Some(SharedString::from(err.user_message()));

                cx.notify();

                return;
            }
        };

        let strategy = self.import_strategy;

        let res = self.store.update(cx, |store, cx| {
            store.import_mcp_servers(parsed, strategy, cx)
        });

        match res {
            Ok(report) => {
                self.import_error = None;
                self.import_open = false;

                self.import_json_input
                    .update(cx, |i, cx| i.set_text_and_emit("", None, cx));

                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Success,
                        tr!(
                            cx,
                            "mcp.import_summary",
                            imported = report.imported_count,
                            updated = report.updated_count,
                            skipped = report.skipped_count
                        ),
                        None,
                        cx,
                    );
                });

                cx.notify();
            }
            Err(err) => {
                self.import_error = Some(SharedString::from(err.to_string()));

                cx.notify();
            }
        }
    }

    fn render_editor_card(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let workspaces = self.store.read(cx).workspaces().to_vec();

        let scope_index = match self.editor_scope {
            McpServerScope::Global => 0,
            McpServerScope::Workspace => 1,
        };

        let transport_index = match self.editor_transport {
            McpServerTransport::Stdio => 0,
            McpServerTransport::Http => 1,
            McpServerTransport::Sse => 2,
        };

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
                SettingRow::new(tr!(cx, "mcp.field_scope")).control(
                    SegmentedControl::new(
                        "mcp-editor-scope",
                        vec![
                            SegmentOption::text(tr!(cx, "mcp.scope_global")),
                            SegmentOption::text(tr!(cx, "mcp.scope_workspace")),
                        ],
                        scope_index,
                    )
                    .on_select(cx.listener(
                        |this, &idx: &usize, _window, cx| {
                            this.editor_scope = if idx == 1 {
                                McpServerScope::Workspace
                            } else {
                                McpServerScope::Global
                            };

                            if this.editor_scope == McpServerScope::Workspace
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
                        },
                    )),
                ),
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
                            this.open_select = open.then_some(OpenMcpSelect::EditorWorkspace);

                            cx.notify();
                        }))
                        .on_select(cx.listener(
                            move |this, &idx: &usize, _window, cx| {
                                this.open_select = None;
                                this.editor_workspace_id = ws_ids.get(idx).cloned();

                                cx.notify();
                            },
                        )),
                    ),
                );
            }
        }

        group = group.row(
            SettingRow::new(tr!(cx, "mcp.field_transport")).control(
                SegmentedControl::new(
                    "mcp-editor-transport",
                    vec![
                        SegmentOption::text("Stdio"),
                        SegmentOption::text("HTTP"),
                        SegmentOption::text("SSE"),
                    ],
                    transport_index,
                )
                .on_select(cx.listener(|this, &idx: &usize, _window, cx| {
                    this.editor_transport = match idx {
                        1 => McpServerTransport::Http,
                        2 => McpServerTransport::Sse,
                        _ => McpServerTransport::Stdio,
                    };

                    cx.notify();
                })),
            ),
        );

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
                    );
            }
        }

        let mut footer = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .px(px(16.0))
            .py(px(10.0));

        if let Some(error) = &self.editor_error {
            footer = footer.child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.danger)
                    .child(error.clone()),
            );
        } else {
            footer = footer.child(div());
        }

        footer = footer.child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    Button::new("mcp-editor-cancel", tr!(cx, "common.cancel"))
                        .size(UiSize::Sm)
                        .ghost()
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.editor_open = false;
                            this.editor_error = None;

                            cx.notify();
                        })),
                )
                .child(
                    Button::new("mcp-editor-save", tr!(cx, "common.save"))
                        .size(UiSize::Sm)
                        .primary()
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.save_editor(cx);
                        })),
                ),
        );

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

        let strategy_index = match self.import_strategy {
            McpImportConflictStrategy::Overwrite => 0,
            McpImportConflictStrategy::Skip => 1,
        };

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

        let mut json_footer = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .pt(px(6.0));

        if let Some(error) = &self.import_error {
            json_footer = json_footer.child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.danger)
                    .child(error.clone()),
            );
        } else {
            json_footer = json_footer.child(div());
        }

        json_footer = json_footer.child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    Button::new("mcp-import-close", tr!(cx, "common.cancel"))
                        .size(UiSize::Xs)
                        .ghost()
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.import_open = false;
                            this.import_error = None;

                            cx.notify();
                        })),
                )
                .child(
                    Button::new("mcp-import-json-submit", tr!(cx, "mcp.import_json_action"))
                        .size(UiSize::Xs)
                        .primary()
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.import_pasted_json(cx);
                        })),
                ),
        );

        SettingGroup::new()
            .title(tr!(cx, "mcp.import_title"))
            .subtitle(tr!(cx, "mcp.import_desc"))
            .row(
                SettingRow::new(tr!(cx, "mcp.conflict_strategy")).control(
                    SegmentedControl::new(
                        "mcp-import-strategy",
                        vec![
                            SegmentOption::text(tr!(cx, "mcp.strategy_overwrite")),
                            SegmentOption::text(tr!(cx, "mcp.strategy_skip")),
                        ],
                        strategy_index,
                    )
                    .on_select(cx.listener(
                        |this, &idx: &usize, _window, cx| {
                            this.import_strategy = if idx == 1 {
                                McpImportConflictStrategy::Skip
                            } else {
                                McpImportConflictStrategy::Overwrite
                            };

                            cx.notify();
                        },
                    )),
                ),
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
                            this.open_select = open.then_some(OpenMcpSelect::ImportScope);

                            cx.notify();
                        }))
                        .on_select(cx.listener(
                            move |this, &idx: &usize, _window, cx| {
                                this.open_select = None;
                                this.import_workspace_id = scope_ids.get(idx).cloned().flatten();

                                cx.notify();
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
                                let res = this
                                    .store
                                    .read(cx)
                                    .bridge()
                                    .clear_all_mcp_server_approvals();

                                if matches!(res, Ok(true)) {
                                    this.overlays.update(cx, |overlays, cx| {
                                        overlays.push_toast(
                                            ToastTone::Info,
                                            tr!(cx, "mcp.approvals_cleared_toast"),
                                            None,
                                            cx,
                                        );
                                    });

                                    cx.notify();
                                }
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
                                            let res = this
                                                .store
                                                .read(cx)
                                                .bridge()
                                                .revoke_mcp_server_approval(&server_name);

                                            if matches!(res, Ok(true)) {
                                                this.overlays.update(cx, |overlays, cx| {
                                                    overlays.push_toast(
                                                        ToastTone::Info,
                                                        tr!(
                                                            cx,
                                                            "mcp.approval_revoked_toast",
                                                            name = server_name.as_str()
                                                        ),
                                                        None,
                                                        cx,
                                                    );
                                                });

                                                cx.notify();
                                            }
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

        let (servers, workspaces, always_allowed) = {
            let store = self.store.read(cx);

            (
                store.mcp_servers().to_vec(),
                store.workspaces().to_vec(),
                store.bridge().list_always_allowed_mcp_servers(),
            )
        };

        let approved_server_keys: HashSet<String> = always_allowed
            .iter()
            .filter_map(|entry| normalize_mcp_server_key(&entry.server_name))
            .collect();

        let ws_names: HashMap<WorkspaceId, String> = workspaces
            .iter()
            .map(|ws| (ws.id.clone(), ws.name.clone()))
            .collect();

        let mut scope_pills = div().flex().items_center().flex_wrap().gap(px(6.0));

        let all_btn = Button::new(
            "mcp-filter-all",
            format!("{} ({})", tr!(cx, "mcp.filter_all"), servers.len()),
        )
        .size(UiSize::Xs);

        let all_btn = if self.scope_filter == McpScopeFilter::All {
            all_btn.primary()
        } else {
            all_btn.secondary()
        };

        scope_pills =
            scope_pills.child(all_btn.on_click(cx.listener(|this, _event, _window, cx| {
                this.scope_filter = McpScopeFilter::All;

                cx.notify();
            })));

        let global_count = servers
            .iter()
            .filter(|s| s.scope == McpServerScope::Global)
            .count();

        let global_btn = Button::new(
            "mcp-filter-global",
            format!("{} ({global_count})", tr!(cx, "mcp.scope_global")),
        )
        .size(UiSize::Xs);

        let global_btn = if self.scope_filter == McpScopeFilter::Global {
            global_btn.primary()
        } else {
            global_btn.secondary()
        };

        scope_pills = scope_pills.child(global_btn.on_click(cx.listener(
            |this, _event, _window, cx| {
                this.scope_filter = McpScopeFilter::Global;

                cx.notify();
            },
        )));

        for (ws_idx, ws) in workspaces.iter().enumerate() {
            let ws_count = servers
                .iter()
                .filter(|s| {
                    s.scope == McpServerScope::Workspace && s.workspace_id.as_ref() == Some(&ws.id)
                })
                .count();

            let ws_id = ws.id.clone();

            let btn = Button::new(
                ("mcp-filter-ws", ws_idx),
                format!("{} ({ws_count})", ws.name),
            )
            .size(UiSize::Xs);

            let btn = if self.scope_filter == McpScopeFilter::Workspace(ws.id.clone()) {
                btn.primary()
            } else {
                btn.secondary()
            };

            scope_pills =
                scope_pills.child(btn.on_click(cx.listener(move |this, _event, _window, cx| {
                    this.scope_filter = McpScopeFilter::Workspace(ws_id.clone());

                    cx.notify();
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
                        div().debug_selector(|| "mcp-add-server".to_string()).child(
                            Button::new("mcp-add-server", tr!(cx, "mcp.add_server"))
                                .size(UiSize::Sm)
                                .primary()
                                .icon(IconName::Plus)
                                .on_click(cx.listener(|this, _event, window, cx| {
                                    this.open_add_editor(window, cx);
                                })),
                        ),
                    ),
            );

        let mut col = div().flex().flex_col().gap(px(14.0)).child(header);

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
            let is_verifying = self.verifying_ids.contains(&server_id);
            let verify_outcome = self.verify_results.get(&server_id);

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
                    .and_then(|id| ws_names.get(id))
                    .cloned()
                    .unwrap_or_else(|| tr!(cx, "mcp.scope_workspace").to_string()),
            };

            let summary = match &server.transport {
                McpTransportConfig::Stdio { command, args, .. } => {
                    if args.is_empty() {
                        command.clone()
                    } else {
                        format!("{command} {}", args.join(" "))
                    }
                }
                McpTransportConfig::Http { url, .. } | McpTransportConfig::Sse { url, .. } => {
                    url.clone()
                }
            };

            let is_always_allowed = normalize_mcp_server_key(&server.name)
                .is_some_and(|key| approved_server_keys.contains(&key));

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

            if let Some(outcome) = verify_outcome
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
            let id_for_toggle = server_id.clone();
            let id_for_delete = server_id;
            let name_for_delete = server.name.clone();
            let store_toggle = self.store.clone();

            let right = div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .flex_shrink_0()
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
                            this.open_edit_editor(&server_for_edit, window, cx);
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
                                this.verify_results.remove(&id_for_delete);

                                this.overlays.update(cx, |overlays, cx| {
                                    overlays.push_toast(
                                        ToastTone::Info,
                                        tr!(
                                            cx,
                                            "mcp.deleted_toast",
                                            name = name_for_delete.as_str()
                                        ),
                                        None,
                                        cx,
                                    );
                                });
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

fn parse_shell_args(raw: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;

    for ch in raw.chars() {
        match quote {
            Some(q) if ch == q => {
                quote = None;
            }
            Some(_) => current.push(ch),
            None if ch == '\'' || ch == '"' => {
                quote = Some(ch);
            }
            None if ch.is_whitespace() => {
                if !current.is_empty() {
                    args.push(mem::take(&mut current));
                }
            }
            None => current.push(ch),
        }
    }

    if !current.is_empty() {
        args.push(current);
    }

    args
}

fn format_shell_args(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            if arg.chars().any(char::is_whitespace) {
                format!("\"{arg}\"")
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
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
