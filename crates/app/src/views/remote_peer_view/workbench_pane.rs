//! Remote workbench surface for [`RemotePeerView`]: SQLite FTS global chat search, workspace
//! management, providers, MCP servers, host diagnostics, and remote paired-device administration.

use gpui::{
    AppContext, Context, Entity, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Task, div, px,
};
use gpui_tokio::Tokio;
use nmd_base::id::{DeviceId, McpServerId, ProviderId};
use nmd_remote::RemoteTransportError;
use nmd_remote_core::protocol::{
    RemoteCapabilityScopes, RemoteCommand, RemoteGlobalSearchPayload, RemoteMcpServerSummary,
    RemotePairedPeerSummary, RemoteWorkbenchDiagnosticsPayload, RemoteWorkspaceSummary,
};
use nmd_ui::{
    ActiveTheme, Badge, Button, Disableable, Divider, Icon, IconName, StyledExt, TextInputView,
    UiSize, UiTone, h_between_gap, h_stack, text_el, trunc_text, v_stack,
};

use crate::app_runtime::DesktopRemotePeerEntry;
use crate::app_state::RemoteSurfaceKind;
use crate::views::remote_peer_view::RemotePeerView;
use crate::views::shell_overlays::OverlayToastExt;

pub(super) struct RemoteWorkbenchState {
    pub(super) search_input: Entity<TextInputView>,
    pub(super) ws_name_input: Entity<TextInputView>,
    pub(super) ws_path_input: Entity<TextInputView>,
    pub(super) search_results: Option<RemoteGlobalSearchPayload>,
    pub(super) searching: bool,
    pub(super) diagnostics: Option<RemoteWorkbenchDiagnosticsPayload>,
    pub(super) mcp_servers: Vec<RemoteMcpServerSummary>,
    pub(super) removed_workspaces: Vec<RemoteWorkspaceSummary>,
    pub(super) remote_peers: Vec<RemotePairedPeerSummary>,
    pub(super) loading: bool,
    pub(super) action_busy: bool,
    pub(super) load_task: Option<Task<()>>,
    pub(super) search_task: Option<Task<()>>,
}

impl RemoteWorkbenchState {
    pub(super) fn new(cx: &mut Context<RemotePeerView>) -> Self {
        let search_input =
            cx.new(|cx| TextInputView::with_rounded("Search remote chats (FTS)...", "", cx));
        let ws_name_input = cx.new(|cx| TextInputView::with_rounded("Workspace name", "", cx));
        let ws_path_input =
            cx.new(|cx| TextInputView::with_rounded("Remote folder path (/path/...)", "", cx));

        Self {
            search_input,
            ws_name_input,
            ws_path_input,
            search_results: None,
            searching: false,
            diagnostics: None,
            mcp_servers: Vec::new(),
            removed_workspaces: Vec::new(),
            remote_peers: Vec::new(),
            loading: false,
            action_busy: false,
            load_task: None,
            search_task: None,
        }
    }

    pub(super) fn cancel_tasks(&mut self) {
        self.load_task = None;
        self.search_task = None;
        self.loading = false;
        self.searching = false;
    }

    pub(super) fn reset_for_host(&mut self) {
        self.cancel_tasks();
        self.search_results = None;
        self.diagnostics = None;
        self.mcp_servers.clear();
        self.removed_workspaces.clear();
        self.remote_peers.clear();
    }
}

impl RemotePeerView {
    pub(super) fn ensure_workbench_loaded(
        &mut self,
        peer: &DesktopRemotePeerEntry,
        cx: &mut Context<Self>,
    ) {
        if self.workbench.diagnostics.is_none() && !self.workbench.loading {
            self.load_remote_workbench(peer.host_id.clone(), cx);
        }
    }

    pub(super) fn load_remote_workbench(&mut self, host_id: DeviceId, cx: &mut Context<Self>) {
        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        self.workbench.loading = true;
        let expected_host = host_id.clone();

        let task = Tokio::spawn(cx, async move {
            let diag_fut = manager.request(host_id.clone(), RemoteCommand::WorkbenchDiagnostics);
            let mcp_fut = manager.request(
                host_id.clone(),
                RemoteCommand::McpServerList { workspace_id: None },
            );
            let removed_fut = manager.request(host_id.clone(), RemoteCommand::WorkspaceListRemoved);
            let peers_fut = manager.request(host_id, RemoteCommand::RemotePeersList);

            let (diag_raw, mcp_raw, removed_raw, peers_raw) =
                tokio::join!(diag_fut, mcp_fut, removed_fut, peers_fut);

            let diagnostics =
                serde_json::from_value::<RemoteWorkbenchDiagnosticsPayload>(diag_raw?)
                    .map_err(|err| RemoteTransportError::Core(err.into()))?;
            let mcp_servers = mcp_raw
                .ok()
                .and_then(|v| serde_json::from_value::<Vec<RemoteMcpServerSummary>>(v).ok())
                .unwrap_or_default();

            let removed_workspaces = removed_raw
                .ok()
                .and_then(|v| serde_json::from_value::<Vec<RemoteWorkspaceSummary>>(v).ok())
                .unwrap_or_default();
            let remote_peers = peers_raw
                .ok()
                .and_then(|v| serde_json::from_value::<Vec<RemotePairedPeerSummary>>(v).ok())
                .unwrap_or_default();

            Ok::<_, RemoteTransportError>((
                diagnostics,
                mcp_servers,
                removed_workspaces,
                remote_peers,
            ))
        });

        self.workbench.load_task = Some(cx.spawn(async move |this, cx| {
            let res = task.await;

            let _ = this.update(cx, |this, cx| {
                if this.loaded_host_id.as_ref() != Some(&expected_host) {
                    return;
                }

                this.workbench.loading = false;
                this.workbench.load_task = None;

                match res {
                    Ok(Ok((diag, mcps, removed, peers))) => {
                        this.workbench.diagnostics = Some(diag);
                        this.workbench.mcp_servers = mcps;
                        this.workbench.removed_workspaces = removed;
                        this.workbench.remote_peers = peers;
                    }
                    Ok(Err(err)) => this.overlays.toast_err(err.to_string(), None, cx),
                    Err(err) => this.overlays.toast_err(err.to_string(), None, cx),
                }

                cx.notify();
            });
        }));
    }

    fn run_remote_search(&mut self, host_id: DeviceId, cx: &mut Context<Self>) {
        let query = self
            .workbench
            .search_input
            .read(cx)
            .text()
            .trim()
            .to_string();

        if query.is_empty() {
            if self.workbench.search_results.take().is_some() {
                cx.notify();
            }
            return;
        }

        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        self.workbench.searching = true;
        cx.notify();

        let expected_host = host_id.clone();

        let task = Tokio::spawn(cx, async move {
            let val = manager
                .request(
                    host_id,
                    RemoteCommand::ChatsSearch {
                        query,
                        workspace_id: None,
                        limit: Some(30),
                    },
                )
                .await?;

            serde_json::from_value::<RemoteGlobalSearchPayload>(val)
                .map_err(|err| RemoteTransportError::Core(err.into()))
        });

        self.workbench.search_task = Some(cx.spawn(async move |this, cx| {
            let res = task.await;

            let _ = this.update(cx, |this, cx| {
                if this.loaded_host_id.as_ref() != Some(&expected_host) {
                    return;
                }

                this.workbench.searching = false;
                this.workbench.search_task = None;

                match res {
                    Ok(Ok(payload)) => this.workbench.search_results = Some(payload),
                    Ok(Err(err)) => this.overlays.toast_err(err.to_string(), None, cx),
                    Err(err) => this.overlays.toast_err(err.to_string(), None, cx),
                }

                cx.notify();
            });
        }));
    }

    fn run_workbench_admin_command(
        &mut self,
        host_id: DeviceId,
        command: RemoteCommand,
        success_toast: &'static str,
        cx: &mut Context<Self>,
    ) {
        if self.workbench.action_busy {
            return;
        }

        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        self.workbench.action_busy = true;
        cx.notify();

        let reload_host = host_id.clone();

        let task = Tokio::spawn(cx, async move { manager.request(host_id, command).await });

        cx.spawn(async move |this, cx| {
            let res = task.await;

            let _ = this.update(cx, |this, cx| {
                this.workbench.action_busy = false;

                match res {
                    Ok(Ok(_)) => {
                        this.overlays.toast_ok(success_toast, None, cx);

                        if let Some(mgr) = this.store.read(cx).runtime().remote_peers() {
                            mgr.refresh_peer(reload_host.clone());
                        }

                        this.load_remote_workbench(reload_host, cx);
                    }
                    Ok(Err(err)) => this.overlays.toast_err(err.to_string(), None, cx),
                    Err(err) => this.overlays.toast_err(err.to_string(), None, cx),
                }

                cx.notify();
            });
        })
        .detach();
    }

    fn add_remote_workspace(&mut self, host_id: DeviceId, cx: &mut Context<Self>) {
        let name = self
            .workbench
            .ws_name_input
            .read(cx)
            .text()
            .trim()
            .to_string();

        let root_path = self
            .workbench
            .ws_path_input
            .read(cx)
            .text()
            .trim()
            .to_string();

        if name.is_empty() || root_path.is_empty() {
            self.overlays
                .toast_err("Enter both workspace name and remote path", None, cx);
            return;
        }

        self.workbench
            .ws_name_input
            .update(cx, |input, cx| input.set_value("", cx));
        self.workbench
            .ws_path_input
            .update(cx, |input, cx| input.set_value("", cx));

        self.run_workbench_admin_command(
            host_id,
            RemoteCommand::WorkspaceAdd {
                name,
                root_path,
                default_provider_id: None,
            },
            "Added remote workspace",
            cx,
        );
    }

    pub(super) fn render_workbench_surface(
        &self,
        peer: &DesktopRemotePeerEntry,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let hover_bg = theme.sidebar_hover;

        // Left column: FTS search + Workspaces + Diagnostics
        let host_search = peer.host_id.clone();
        let host_add_ws = peer.host_id.clone();

        let mut search_hits_col = v_stack(3.0).w_full();

        if self.workbench.searching {
            search_hits_col =
                search_hits_col.child(text_el(12.0, theme.fg_muted, "Searching remote chats..."));
        } else if let Some(results) = &self.workbench.search_results {
            if results.hits.is_empty() {
                search_hits_col =
                    search_hits_col.child(text_el(12.0, theme.fg_muted, "No matching chats."));
            } else {
                for hit in &results.hits {
                    let host_jump = peer.host_id.clone();
                    let chat_jump = hit.chat_id.clone();

                    let mut item = v_stack(2.0)
                        .id(SharedString::from(format!(
                            "remote-search-hit-{}",
                            hit.chat_id.as_str()
                        )))
                        .w_full()
                        .px(px(8.0))
                        .py(px(6.0))
                        .rounded(px(6.0))
                        .cursor_pointer()
                        .bg(theme.bg_panel)
                        .hover(move |s| s.bg(hover_bg))
                        .on_click(cx.listener(move |this, _ev, _window, cx| {
                            this.remote_peers.update(cx, |rp, cx| {
                                rp.select_remote_chat(host_jump.clone(), chat_jump.clone(), cx);
                                rp.set_active_surface(RemoteSurfaceKind::Chat, cx);
                            });
                        }))
                        .child(
                            h_between_gap(6.0)
                                .child(
                                    trunc_text(12.5, theme.fg_primary, hit.title.clone())
                                        .font_weight(FontWeight::MEDIUM),
                                )
                                .child(
                                    Badge::new(hit.workspace_name.clone()).tone(UiTone::Neutral),
                                ),
                        );

                    if let Some(snippet) = &hit.snippet {
                        item = item.child(trunc_text(11.5, theme.fg_muted, snippet.clone()));
                    }

                    search_hits_col = search_hits_col.child(item);
                }
            }
        }

        let mut ws_col = v_stack(4.0).w_full();

        for ws in &peer.workspaces {
            let host_rm = peer.host_id.clone();
            let ws_rm = ws.id.clone();

            ws_col = ws_col.child(
                h_between_gap(6.0)
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded(px(6.0))
                    .bg(theme.bg_panel)
                    .child(
                        v_stack(1.0)
                            .flex_min_w_0()
                            .child(trunc_text(12.5, theme.fg_primary, ws.name.clone()))
                            .child(trunc_text(11.0, theme.fg_muted, ws.root_path.clone())),
                    )
                    .child(
                        Button::new(
                            SharedString::from(format!("remote-ws-rm-{}", ws.id.as_str())),
                            "Remove",
                        )
                        .size(UiSize::Xs)
                        .secondary()
                        .disabled(self.workbench.action_busy)
                        .on_click(cx.listener(
                            move |this, _ev, _window, cx| {
                                this.run_workbench_admin_command(
                                    host_rm.clone(),
                                    RemoteCommand::WorkspaceRemove {
                                        workspace_id: ws_rm.clone(),
                                        keep_data: Some(true),
                                    },
                                    "Removed remote workspace",
                                    cx,
                                );
                            },
                        )),
                    ),
            );
        }

        for ws in &self.workbench.removed_workspaces {
            let host_restore = peer.host_id.clone();
            let ws_restore = ws.id.clone();

            ws_col = ws_col.child(
                h_between_gap(6.0)
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded(px(6.0))
                    .bg(Hsla::transparent_black())
                    .child(
                        h_stack(6.0)
                            .flex_min_w_0()
                            .child(Badge::new("Removed").tone(UiTone::Neutral))
                            .child(trunc_text(12.0, theme.fg_muted, ws.name.clone())),
                    )
                    .child(
                        Button::new(
                            SharedString::from(format!("remote-ws-restore-{}", ws.id.as_str())),
                            "Restore",
                        )
                        .size(UiSize::Xs)
                        .secondary()
                        .disabled(self.workbench.action_busy)
                        .on_click(cx.listener(
                            move |this, _ev, _window, cx| {
                                this.run_workbench_admin_command(
                                    host_restore.clone(),
                                    RemoteCommand::WorkspaceRestore {
                                        workspace_id: ws_restore.clone(),
                                    },
                                    "Restored remote workspace",
                                    cx,
                                );
                            },
                        )),
                    ),
            );
        }

        let diag_box = if let Some(diag) = &self.workbench.diagnostics {
            v_stack(4.0)
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(theme.bg_panel)
                .child(text_el(
                    12.0,
                    theme.fg_primary,
                    format!(
                        "{} • v{} (proto v{})",
                        diag.host_name, diag.app_version, diag.protocol_version
                    ),
                ))
                .child(text_el(
                    11.5,
                    theme.fg_muted,
                    format!(
                        "Workspaces: {} | Chats: {}/{} | Providers: {} | MCP: {} | Bots: {}",
                        diag.workspace_count,
                        diag.active_chat_count,
                        diag.total_chat_count,
                        diag.provider_count,
                        diag.mcp_server_count,
                        diag.bot_count
                    ),
                ))
                .child(text_el(
                    11.5,
                    theme.fg_muted,
                    format!(
                        "Paired devices: {} | Connected now: {}",
                        diag.paired_device_count, diag.connected_device_count
                    ),
                ))
        } else {
            v_stack(4.0).child(text_el(
                12.0,
                theme.fg_muted,
                if self.workbench.loading {
                    "Loading diagnostics..."
                } else {
                    "Diagnostics unavailable."
                },
            ))
        };

        let left_col = div()
            .id("remote-workbench-left-scroll")
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_y_scroll()
            .p(px(16.0))
            .child(
                v_stack(14.0)
                    .w_full()
                    .child(
                        v_stack(6.0)
                            .child(
                                text_el(11.5, theme.fg_muted, "GLOBAL CHAT SEARCH (FTS)")
                                    .font_weight(FontWeight::SEMIBOLD),
                            )
                            .child(
                                h_stack(6.0)
                                    .w_full()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .child(self.workbench.search_input.clone()),
                                    )
                                    .child(
                                        Button::new("remote-fts-search-btn", "Search")
                                            .size(UiSize::Xs)
                                            .primary()
                                            .icon(IconName::Search)
                                            .disabled(self.workbench.searching)
                                            .on_click(cx.listener(
                                                move |this, _ev, _window, cx| {
                                                    this.run_remote_search(host_search.clone(), cx);
                                                },
                                            )),
                                    ),
                            )
                            .child(search_hits_col),
                    )
                    .child(Divider::horizontal())
                    .child(
                        v_stack(6.0)
                            .child(
                                text_el(11.5, theme.fg_muted, "WORKSPACES")
                                    .font_weight(FontWeight::SEMIBOLD),
                            )
                            .child(
                                h_stack(6.0)
                                    .w_full()
                                    .child(
                                        div()
                                            .w(px(140.0))
                                            .child(self.workbench.ws_name_input.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .child(self.workbench.ws_path_input.clone()),
                                    )
                                    .child(
                                        Button::new("remote-ws-add-btn", "Add")
                                            .size(UiSize::Xs)
                                            .primary()
                                            .icon(IconName::Plus)
                                            .disabled(self.workbench.action_busy)
                                            .on_click(cx.listener(
                                                move |this, _ev, _window, cx| {
                                                    this.add_remote_workspace(
                                                        host_add_ws.clone(),
                                                        cx,
                                                    );
                                                },
                                            )),
                                    ),
                            )
                            .child(ws_col),
                    )
                    .child(Divider::horizontal())
                    .child(
                        v_stack(6.0)
                            .child(
                                text_el(11.5, theme.fg_muted, "HOST DIAGNOSTICS")
                                    .font_weight(FontWeight::SEMIBOLD),
                            )
                            .child(diag_box),
                    ),
            );

        // Right column: Providers + MCP Servers + Paired Devices
        let mut providers_col = v_stack(4.0).w_full();

        for provider in &peer.providers {
            let host_toggle = peer.host_id.clone();
            let pid_toggle: ProviderId = provider.id.clone();
            let next_enabled = !provider.enabled;

            let host_probe = peer.host_id.clone();
            let pid_probe: ProviderId = provider.id.clone();

            providers_col = providers_col.child(
                h_between_gap(6.0)
                    .px(px(8.0))
                    .py(px(5.0))
                    .rounded(px(6.0))
                    .bg(theme.bg_panel)
                    .child(
                        h_stack(6.0)
                            .flex_min_w_0()
                            .child(trunc_text(12.5, theme.fg_primary, provider.name.clone()))
                            .child(
                                Badge::new(if provider.enabled {
                                    "Enabled"
                                } else {
                                    "Disabled"
                                })
                                .tone(if provider.enabled {
                                    UiTone::Ok
                                } else {
                                    UiTone::Neutral
                                }),
                            ),
                    )
                    .child(
                        h_stack(4.0)
                            .flex_shrink_0()
                            .child(
                                Button::new(
                                    SharedString::from(format!(
                                        "remote-prov-probe-{}",
                                        provider.id.as_str()
                                    )),
                                    "Probe",
                                )
                                .size(UiSize::Xs)
                                .secondary()
                                .disabled(self.workbench.action_busy)
                                .on_click(cx.listener(
                                    move |this, _ev, _window, cx| {
                                        this.run_workbench_admin_command(
                                            host_probe.clone(),
                                            RemoteCommand::ProviderProbe {
                                                provider_id: pid_probe.clone(),
                                            },
                                            "Provider probe finished",
                                            cx,
                                        );
                                    },
                                )),
                            )
                            .child(
                                Button::new(
                                    SharedString::from(format!(
                                        "remote-prov-toggle-{}",
                                        provider.id.as_str()
                                    )),
                                    if next_enabled { "Enable" } else { "Disable" },
                                )
                                .size(UiSize::Xs)
                                .secondary()
                                .disabled(self.workbench.action_busy)
                                .on_click(cx.listener(
                                    move |this, _ev, _window, cx| {
                                        this.run_workbench_admin_command(
                                            host_toggle.clone(),
                                            RemoteCommand::ProviderSetEnabled {
                                                provider_id: pid_toggle.clone(),
                                                enabled: next_enabled,
                                            },
                                            "Updated remote provider",
                                            cx,
                                        );
                                    },
                                )),
                            ),
                    ),
            );
        }

        let mut mcp_col = v_stack(4.0).w_full();

        if self.workbench.mcp_servers.is_empty() {
            mcp_col = mcp_col.child(text_el(12.0, theme.fg_muted, "No MCP servers configured."));
        } else {
            for mcp in &self.workbench.mcp_servers {
                let host_del = peer.host_id.clone();
                let mcp_id_del: McpServerId = mcp.id.clone();

                let subtitle = mcp
                    .command
                    .clone()
                    .or_else(|| mcp.url.clone())
                    .unwrap_or_default();

                mcp_col = mcp_col.child(
                    h_between_gap(6.0)
                        .px(px(8.0))
                        .py(px(5.0))
                        .rounded(px(6.0))
                        .bg(theme.bg_panel)
                        .child(
                            v_stack(1.0)
                                .flex_min_w_0()
                                .child(
                                    h_stack(6.0)
                                        .child(trunc_text(12.5, theme.fg_primary, mcp.name.clone()))
                                        .child(
                                            Badge::new(if mcp.enabled {
                                                "Enabled"
                                            } else {
                                                "Disabled"
                                            })
                                            .tone(
                                                if mcp.enabled {
                                                    UiTone::Ok
                                                } else {
                                                    UiTone::Neutral
                                                },
                                            ),
                                        ),
                                )
                                .child(trunc_text(11.0, theme.fg_muted, subtitle)),
                        )
                        .child(
                            Button::new(
                                SharedString::from(format!("remote-mcp-del-{}", mcp.id.as_str())),
                                "Delete",
                            )
                            .size(UiSize::Xs)
                            .secondary()
                            .icon(IconName::Trash)
                            .disabled(self.workbench.action_busy)
                            .on_click(cx.listener(
                                move |this, _ev, _window, cx| {
                                    this.run_workbench_admin_command(
                                        host_del.clone(),
                                        RemoteCommand::McpServerDelete {
                                            server_id: mcp_id_del.clone(),
                                        },
                                        "Deleted remote MCP server",
                                        cx,
                                    );
                                },
                            )),
                        ),
                );
            }
        }

        let mut peers_col = v_stack(4.0).w_full();

        for paired in &self.workbench.remote_peers {
            let host_scope = peer.host_id.clone();
            let dev_scope = paired.device_id.clone();
            let is_ro = paired.scopes.is_read_only();

            let next_scopes = if is_ro {
                RemoteCapabilityScopes::personal_default()
            } else {
                RemoteCapabilityScopes::read_only()
            };

            let host_revoke = peer.host_id.clone();
            let dev_revoke = paired.device_id.clone();

            peers_col = peers_col.child(
                h_between_gap(6.0)
                    .px(px(8.0))
                    .py(px(5.0))
                    .rounded(px(6.0))
                    .bg(theme.bg_panel)
                    .child(
                        h_stack(6.0)
                            .flex_min_w_0()
                            .child(
                                Icon::new(IconName::Monitor)
                                    .size(px(13.0))
                                    .color(theme.fg_muted),
                            )
                            .child(trunc_text(
                                12.5,
                                theme.fg_primary,
                                paired.device_name.clone(),
                            ))
                            .child(
                                Badge::new(if is_ro { "Read-Only" } else { "Full Control" })
                                    .tone(if is_ro { UiTone::Warn } else { UiTone::Accent }),
                            ),
                    )
                    .child(
                        h_stack(4.0)
                            .flex_shrink_0()
                            .child(
                                Button::new(
                                    SharedString::from(format!(
                                        "remote-peer-scope-{}",
                                        paired.device_id.as_str()
                                    )),
                                    if is_ro { "Grant Full" } else { "Read-Only" },
                                )
                                .size(UiSize::Xs)
                                .secondary()
                                .disabled(self.workbench.action_busy)
                                .on_click(cx.listener(
                                    move |this, _ev, _window, cx| {
                                        this.run_workbench_admin_command(
                                            host_scope.clone(),
                                            RemoteCommand::RemotePeerSetScopes {
                                                device_id: dev_scope.clone(),
                                                scopes: next_scopes,
                                            },
                                            "Updated remote device permissions",
                                            cx,
                                        );
                                    },
                                )),
                            )
                            .child(
                                Button::new(
                                    SharedString::from(format!(
                                        "remote-peer-revoke-{}",
                                        paired.device_id.as_str()
                                    )),
                                    "Revoke",
                                )
                                .size(UiSize::Xs)
                                .secondary()
                                .disabled(self.workbench.action_busy)
                                .on_click(cx.listener(
                                    move |this, _ev, _window, cx| {
                                        this.run_workbench_admin_command(
                                            host_revoke.clone(),
                                            RemoteCommand::RemotePeerRevoke {
                                                device_id: dev_revoke.clone(),
                                            },
                                            "Revoked paired device on remote host",
                                            cx,
                                        );
                                    },
                                )),
                            ),
                    ),
            );
        }

        let right_col = div()
            .id("remote-workbench-right-scroll")
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_y_scroll()
            .p(px(16.0))
            .child(
                v_stack(14.0)
                    .w_full()
                    .child(
                        v_stack(6.0)
                            .child(
                                text_el(11.5, theme.fg_muted, "PROVIDERS")
                                    .font_weight(FontWeight::SEMIBOLD),
                            )
                            .child(providers_col),
                    )
                    .child(Divider::horizontal())
                    .child(
                        v_stack(6.0)
                            .child(
                                text_el(11.5, theme.fg_muted, "MCP SERVERS (REDACTED)")
                                    .font_weight(FontWeight::SEMIBOLD),
                            )
                            .child(mcp_col),
                    )
                    .child(Divider::horizontal())
                    .child(
                        v_stack(6.0)
                            .child(
                                text_el(11.5, theme.fg_muted, "PAIRED DEVICES ON REMOTE HOST")
                                    .font_weight(FontWeight::SEMIBOLD),
                            )
                            .child(peers_col),
                    ),
            );

        div()
            .flex()
            .flex_row()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(left_col)
            .child(div().w(px(1.0)).h_full().bg(theme.border_subtle))
            .child(right_col)
            .into_any_element()
    }
}
