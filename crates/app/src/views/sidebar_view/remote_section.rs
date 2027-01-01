//! Native sidebar rendering for paired remote computers' workspaces and chats.
//!
//! Renders each paired remote computer directly below local `Workspaces` using the exact same
//! collapsible folder, hover action strip, inline rename, context menu, and chat-row grammar
//! as local workspaces so selecting any remote chat opens in `WorkspaceView` seamlessly.

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, Context, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton,
    MouseDownEvent, ParentElement, SharedString, StatefulInteractiveElement, Styled, div, point,
    px,
};
use gpui_tokio::Tokio;
use nmd_base::id::{ChatId, DeviceId, ProviderId, WorkspaceId};
use nmd_i18n::tr;
use nmd_protocol::chat::ChatPhase;
use nmd_protocol::workspace::{ChatLifecycle, ChatType};
use nmd_remote::HostConnectionState;
use nmd_remote_core::protocol::{
    RemoteChatSummary, RemoteCommand, RemoteConnectionPath, RemoteWorkspaceSummary,
};
use nmd_ui::{
    ActiveTheme, Button, CollapsibleReveal, Divider, DotPulseSpinner, Icon, IconName, MenuTrigger,
    StyledExt, UiSize, h_between_gap, h_stack, text_el, tooltip_text, trunc_text, v_flex, v_stack,
};

use crate::app_runtime::DesktopRemotePeerEntry;
use crate::app_state::{ActiveSurface, HostTarget, display_chat_title, format_relative_time};
use crate::views::shell_overlays::OverlayToastExt;
use crate::views::sidebar_view::row_chrome::{
    sidebar_action_icon_button, sidebar_hover_actions_strip,
};
use crate::views::sidebar_view::{
    SidebarContextMenu, SidebarEvent, SidebarInlineEdit, SidebarMenuAnchor, SidebarView,
    WORKSPACE_TAB_BODY_INDENT,
};
use crate::views::workspace_icon::WorkspaceIcon;

fn remote_host_disclosure_key(host_id: &DeviceId) -> SharedString {
    SharedString::from(format!("remote-host:{}", host_id.as_str()))
}

fn remote_ws_disclosure_key(host_id: &DeviceId, workspace_id: &WorkspaceId) -> SharedString {
    SharedString::from(format!(
        "remote-ws:{}:{}",
        host_id.as_str(),
        workspace_id.as_str()
    ))
}

fn remote_connection_indicator(state: &HostConnectionState) -> (IconName, f32, &'static str) {
    match state {
        HostConnectionState::Online {
            path: RemoteConnectionPath::Lan,
        } => (IconName::Radio, 1.0, "LAN"),
        HostConnectionState::Online {
            path: RemoteConnectionPath::Relay,
        } => (IconName::Cloud, 1.0, "Relay"),
        HostConnectionState::Online { .. } => (IconName::Radio, 1.0, "Online"),
        HostConnectionState::Connecting | HostConnectionState::Reconnecting => {
            (IconName::Cloud, 0.55, "Connecting…")
        }
        HostConnectionState::Disconnected
        | HostConnectionState::Offline
        | HostConnectionState::Refused
        | HostConnectionState::VersionMismatch { .. }
        | HostConnectionState::Unreachable { .. } => (IconName::CloudOff, 0.45, "Offline"),
    }
}

impl SidebarView {
    pub(super) fn is_remote_target_active(&self) -> bool {
        matches!(self.remote_active_target, HostTarget::Remote(_))
    }

    pub(super) fn remote_peer_default_provider(
        &self,
        host_id: &DeviceId,
        workspace_id: &WorkspaceId,
    ) -> Option<ProviderId> {
        let peer = self
            .remote_sidebar_peers
            .iter()
            .find(|p| &p.host_id == host_id)?;

        let ws_default = peer
            .workspaces
            .iter()
            .find(|w| &w.id == workspace_id)
            .and_then(|w| w.default_provider_id.clone());

        ws_default.or_else(|| {
            peer.providers
                .iter()
                .find(|p| p.enabled)
                .or_else(|| peer.providers.first())
                .map(|p| p.id.clone())
        })
    }

    pub(super) fn create_remote_workspace_chat(
        &mut self,
        host_id: DeviceId,
        workspace_id: WorkspaceId,
        provider_id: ProviderId,
        cx: &mut Context<Self>,
    ) {
        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        let host_select = host_id.clone();

        let task = Tokio::spawn(cx, async move {
            manager
                .create_chat(host_id, workspace_id, provider_id)
                .await
        });

        cx.spawn(async move |this, cx| {
            let res = task.await;

            let _ = this.update(cx, |this, cx| match res {
                Ok(Ok(summary)) => {
                    this.remote_peers.update(cx, |rp, cx| {
                        rp.select_remote_chat(host_select, summary.chat_id, cx);
                    });
                    this.store.update(cx, |store, cx| {
                        store.set_surface(ActiveSurface::Workspace, cx);
                    });
                    cx.emit(SidebarEvent::RemoteChatTabClicked);
                }
                Ok(Err(err)) => this.overlays.toast_err(err.to_string(), None, cx),
                Err(err) => this.overlays.toast_err(err.to_string(), None, cx),
            });
        })
        .detach();
    }

    pub(super) fn fork_remote_chat(
        &mut self,
        host_id: DeviceId,
        chat_id: ChatId,
        cx: &mut Context<Self>,
    ) {
        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        let host_select = host_id.clone();

        let task = Tokio::spawn(cx, async move {
            manager.fork_chat(host_id, chat_id, None).await
        });

        cx.spawn(async move |this, cx| {
            let res = task.await;

            let _ = this.update(cx, |this, cx| match res {
                Ok(Ok(summary)) => {
                    this.remote_peers.update(cx, |rp, cx| {
                        rp.select_remote_chat(host_select, summary.chat_id, cx);
                    });
                    this.store.update(cx, |store, cx| {
                        store.set_surface(ActiveSurface::Workspace, cx);
                    });
                    cx.emit(SidebarEvent::RemoteChatTabClicked);
                }
                Ok(Err(err)) => this.overlays.toast_err(err.to_string(), None, cx),
                Err(err) => this.overlays.toast_err(err.to_string(), None, cx),
            });
        })
        .detach();
    }

    pub(super) fn retry_remote_peer(&self, host_id: DeviceId, cx: &Context<Self>) {
        if let Some(manager) = self.store.read(cx).runtime().remote_peers() {
            manager.retry_peer(host_id.clone());
            manager.refresh_peer(host_id);
        }
    }

    pub(super) fn render_remote_peers_sections(
        &self,
        current_ms: u64,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        if self.remote_sidebar_peers.is_empty() {
            return Vec::new();
        }

        let selected_remote = if self.last_slice.active_surface == ActiveSurface::Workspace
            && matches!(self.remote_active_target, HostTarget::Remote(_))
        {
            self.remote_selected_chat.as_ref()
        } else {
            None
        };

        let mut sections = Vec::with_capacity(self.remote_sidebar_peers.len());

        for peer in &self.remote_sidebar_peers {
            sections.push(
                self.render_remote_peer_section(peer, selected_remote, current_ms, cx)
                    .into_any_element(),
            );
        }

        sections
    }

    fn render_remote_peer_section(
        &self,
        peer: &DesktopRemotePeerEntry,
        selected_remote: Option<&(DeviceId, ChatId)>,
        current_ms: u64,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let hover_surface = theme.sidebar_hover;
        let host_key = remote_host_disclosure_key(&peer.host_id);
        let is_open = self.disclosures.is_open(&host_key);
        let is_mounted = self.disclosures.is_mounted(&host_key);
        let initial_open = self.disclosures.initial_open(&host_key);
        let (conn_icon, conn_opacity, conn_tooltip) =
            remote_connection_indicator(&peer.connection_state);

        let toggle_key = host_key.clone();
        let header_id =
            SharedString::from(format!("sidebar-remote-host-{}", peer.host_id.as_str()));
        let indicator_id = SharedString::from(format!(
            "sidebar-remote-host-conn-{}",
            peer.host_id.as_str()
        ));

        let header = h_between_gap(6.0)
            .id(header_id)
            .w_full()
            .h(px(28.0))
            .px(px(6.0))
            .rounded(px(6.0))
            .cursor_pointer()
            .hover(move |style| style.bg(hover_surface))
            .on_click(cx.listener(move |this, _ev, _window, cx| {
                this.disclosures.toggle(
                    toggle_key.clone(),
                    |this| &mut this.disclosures,
                    |_, _, _| {},
                    cx,
                );

                cx.notify();
            }))
            .child(
                h_stack(6.0)
                    .flex_min_w_0()
                    .child(
                        Icon::new(if is_open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(px(12.0))
                        .color(theme.fg_muted),
                    )
                    .child(Icon::new(IconName::Monitor).size(px(13.0)).color(
                        if peer.connection_state.is_online() {
                            theme.fg_secondary
                        } else {
                            theme.fg_muted
                        },
                    ))
                    .child(
                        trunc_text(11.5, theme.fg_muted, peer.host_name.clone())
                            .font_weight(FontWeight::MEDIUM),
                    ),
            )
            .child(
                div()
                    .id(indicator_id)
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .size(px(18.0))
                    .tooltip(tooltip_text(conn_tooltip))
                    .child(
                        Icon::new(conn_icon)
                            .size(px(13.0))
                            .color(theme.fg_muted.opacity(conn_opacity)),
                    ),
            );

        let mut section = v_flex()
            .w_full()
            .child(div().mx(px(2.0)).my(px(4.0)).child(Divider::horizontal()))
            .child(header);

        if !is_mounted {
            return section;
        }

        let mut body = v_stack(6.0).relative().pb(px(8.0)).w_full();

        if peer.workspaces.is_empty() {
            let status_text = if peer.syncing {
                "Syncing workspaces…".to_string()
            } else if peer.connection_state.is_online() {
                tr!(cx, "settings.workspaces_empty").to_string()
            } else {
                "Offline".to_string()
            };

            let retry_host = peer.host_id.clone();

            body = body.child(
                h_between_gap(8.0)
                    .pad_xy(8.0, 6.0)
                    .child(text_el(12.0, theme.fg_muted.opacity(0.65), status_text))
                    .when(!peer.connection_state.is_online(), |el| {
                        el.child(
                            Button::new(
                                SharedString::from(format!(
                                    "sidebar-remote-retry-{}",
                                    retry_host.as_str()
                                )),
                                "Retry",
                            )
                            .size(UiSize::Xs)
                            .secondary()
                            .on_click(cx.listener(
                                move |this, _ev, _window, cx| {
                                    this.retry_remote_peer(retry_host.clone(), cx);
                                },
                            )),
                        )
                    }),
            );
        } else {
            for ws in &peer.workspaces {
                body = body.child(self.render_remote_workspace_group(
                    peer,
                    ws,
                    selected_remote,
                    current_ms,
                    cx,
                ));
            }
        }

        if !is_open {
            body = body.child(div().absolute().inset_0().occlude());
        }

        section = section.child(
            div().w_full().child(
                CollapsibleReveal::new(
                    SharedString::from(format!("sidebar-remote-reveal-{}", peer.host_id.as_str())),
                    is_open,
                    body,
                )
                .initial_open(initial_open),
            ),
        );

        section
    }

    fn render_remote_workspace_group(
        &self,
        peer: &DesktopRemotePeerEntry,
        workspace: &RemoteWorkspaceSummary,
        selected_remote: Option<&(DeviceId, ChatId)>,
        current_ms: u64,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let ws_key = remote_ws_disclosure_key(&peer.host_id, &workspace.id);
        let is_open = self.disclosures.is_open(&ws_key);
        let is_mounted = self.disclosures.is_mounted(&ws_key);
        let initial_open = self.disclosures.initial_open(&ws_key);

        let is_editing_ws =
            self.inline_rename
                .is_editing_target(&SidebarInlineEdit::RemoteWorkspace {
                    host_id: peer.host_id.clone(),
                    workspace_id: workspace.id.clone(),
                });

        let is_ws_more_open = self
            .open_remote_workspace_menu_id()
            .is_some_and(|(h, w)| h == &peer.host_id && w == &workspace.id);
        let is_new_tab_open = self
            .open_remote_new_tab_menu_id()
            .is_some_and(|(h, w)| h == &peer.host_id && w == &workspace.id);
        let is_ws_menu_open = is_ws_more_open || is_new_tab_open;

        let hover_surface = theme.sidebar_hover;
        let base_fg = theme.fg_muted;
        let hover_fg = theme.fg_secondary;

        let ws_header = if is_editing_ws {
            self.render_inline_rename_row(
                SharedString::from(format!(
                    "remote-ws-header-edit-{}-{}",
                    peer.host_id.as_str(),
                    workspace.id.as_str()
                )),
                format!(
                    "remote-ws-header-edit:{}:{}",
                    peer.host_id.as_str(),
                    workspace.id.as_str()
                ),
                7.0,
                Some(
                    WorkspaceIcon::new(workspace.temporary, workspace.pinned)
                        .open(is_open)
                        .size(px(16.0))
                        .color(hover_fg)
                        .cutout_bg(theme.sidebar_selected)
                        .into_any_element(),
                ),
                cx,
            )
        } else {
            let ws_group = SharedString::from(format!(
                "remote-ws-row-{}-{}",
                peer.host_id.as_str(),
                workspace.id.as_str()
            ));

            let header_bg = if is_ws_menu_open {
                hover_surface
            } else {
                Hsla::transparent_black()
            };

            let ws_icon = WorkspaceIcon::new(workspace.temporary, workspace.pinned)
                .open(is_open)
                .size(px(16.0))
                .color(if is_ws_menu_open { hover_fg } else { base_fg })
                .group_hover_color(ws_group.clone(), hover_fg)
                .cutout_bg(if is_ws_menu_open {
                    hover_surface
                } else {
                    theme.bg_frame
                })
                .cutout_group_hover_bg(ws_group.clone(), hover_surface);

            let this_ws_more = cx.entity().clone();
            let this_ws_new_tab = cx.entity().clone();
            let host_id_more = peer.host_id.clone();
            let ws_id_more = workspace.id.clone();
            let ws_name_more = workspace.name.clone();
            let ws_root_more = workspace.root_path.clone();

            let ws_more_btn = MenuTrigger::new(sidebar_action_icon_button(
                SharedString::from(format!(
                    "remote-ws-more-{}-{}",
                    peer.host_id.as_str(),
                    workspace.id.as_str()
                )),
                format!(
                    "remote-ws-more:{}:{}",
                    peer.host_id.as_str(),
                    workspace.id.as_str()
                ),
                SharedString::from(format!(
                    "remote-ws-more-btn-{}-{}",
                    peer.host_id.as_str(),
                    workspace.id.as_str()
                )),
                IconName::EllipsisVertical,
                px(13.0),
                theme,
            ))
            .open(is_ws_more_open)
            .on_open(move |bounds, _window, cx| {
                let host_id = host_id_more.clone();
                let workspace_id = ws_id_more.clone();
                let name = ws_name_more.clone();
                let root_path = ws_root_more.clone();

                this_ws_more.update(cx, |this, cx| {
                    this.context_menu.open(
                        SidebarContextMenu::RemoteWorkspace {
                            host_id,
                            workspace_id,
                            name,
                            root_path,
                            anchor: SidebarMenuAnchor::Button(bounds),
                        },
                        cx,
                    );
                });
            });

            let host_id_new = peer.host_id.clone();
            let ws_id_new = workspace.id.clone();

            let ws_add_btn = MenuTrigger::new(
                sidebar_action_icon_button(
                    SharedString::from(format!(
                        "remote-ws-add-chat-{}-{}",
                        peer.host_id.as_str(),
                        workspace.id.as_str()
                    )),
                    format!(
                        "remote-ws-add-chat:{}:{}",
                        peer.host_id.as_str(),
                        workspace.id.as_str()
                    ),
                    SharedString::from(format!(
                        "remote-ws-add-btn-{}-{}",
                        peer.host_id.as_str(),
                        workspace.id.as_str()
                    )),
                    IconName::Plus,
                    px(14.0),
                    theme,
                )
                .tooltip(tooltip_text(tr!(cx, "nav.new_chat"))),
            )
            .open(is_new_tab_open)
            .on_open(move |bounds, _window, cx| {
                let host_id = host_id_new.clone();
                let workspace_id = ws_id_new.clone();

                this_ws_new_tab.update(cx, |this, cx| {
                    this.context_menu.open(
                        SidebarContextMenu::RemoteNewTab {
                            host_id,
                            workspace_id,
                            anchor: SidebarMenuAnchor::Button(bounds),
                        },
                        cx,
                    );
                });
            });

            let toggle_key = ws_key.clone();
            let host_id_ctx = peer.host_id.clone();
            let ws_id_ctx = workspace.id.clone();
            let ws_name_ctx = workspace.name.clone();
            let ws_root_ctx = workspace.root_path.clone();

            div()
                .id(ws_group.clone())
                .group(ws_group.clone())
                .relative()
                .flex()
                .items_center()
                .justify_between()
                .w_full()
                .h(px(32.0))
                .rounded(px(8.0))
                .bg(header_bg)
                .cursor_pointer()
                .hover(move |style| style.bg(hover_surface))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _ev, _window, cx| {
                        this.disclosures.toggle(
                            toggle_key.clone(),
                            |this| &mut this.disclosures,
                            |_, _, _| {},
                            cx,
                        );

                        cx.notify();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, _window, cx| {
                        cx.stop_propagation();

                        this.context_menu.open(
                            SidebarContextMenu::RemoteWorkspace {
                                host_id: host_id_ctx.clone(),
                                workspace_id: ws_id_ctx.clone(),
                                name: ws_name_ctx.clone(),
                                root_path: ws_root_ctx.clone(),
                                anchor: SidebarMenuAnchor::Cursor(
                                    event.position + point(px(2.0), px(2.0)),
                                ),
                            },
                            cx,
                        );
                    }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .flex_min_w_0()
                        .h_full()
                        .pl(px(8.0))
                        .pr(px(8.0))
                        .child(ws_icon)
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(13.0))
                                .line_height(px(18.0))
                                .font_weight(FontWeight::NORMAL)
                                .text_color(if is_ws_menu_open { hover_fg } else { base_fg })
                                .group_hover(ws_group.clone(), move |style| {
                                    style.text_color(hover_fg)
                                })
                                .child(workspace.name.clone()),
                        ),
                )
                .child(
                    sidebar_hover_actions_strip(
                        format!(
                            "remote-ws-actions:{}:{}",
                            peer.host_id.as_str(),
                            workspace.id.as_str()
                        ),
                        hover_surface,
                        18.0,
                        7.0,
                        is_ws_menu_open,
                        ws_group,
                    )
                    .child(ws_more_btn)
                    .child(ws_add_btn),
                )
                .into_any_element()
        };

        let mut group = v_flex().child(ws_header);

        if !is_mounted {
            return group;
        }

        let chats: Vec<&RemoteChatSummary> = peer
            .chats
            .iter()
            .filter(|chat| {
                chat.workspace_id == workspace.id
                    && chat.chat_type == ChatType::Main
                    && chat.lifecycle == ChatLifecycle::Open
            })
            .collect();

        let mut body = v_stack(1.0)
            .relative()
            .pt(px(1.0))
            .pl(px(WORKSPACE_TAB_BODY_INDENT))
            .w_full();

        if chats.is_empty() {
            body = body.child(
                div()
                    .pl(px(10.0))
                    .pr(px(8.0))
                    .py(px(6.0))
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted.opacity(0.60))
                    .child(tr!(cx, "chat.none")),
            );
        } else {
            for chat in chats {
                let is_selected =
                    selected_remote.is_some_and(|(h, c)| h == &peer.host_id && c == &chat.chat_id);

                body = body.child(self.render_remote_chat_row(
                    peer,
                    chat,
                    is_selected,
                    current_ms,
                    cx,
                ));
            }
        }

        if !is_open {
            body = body.child(div().absolute().inset_0().occlude());
        }

        group = group.child(
            div().w_full().child(
                CollapsibleReveal::new(
                    SharedString::from(format!(
                        "remote-ws-body-reveal-{}-{}",
                        peer.host_id.as_str(),
                        workspace.id.as_str()
                    )),
                    is_open,
                    body,
                )
                .initial_open(initial_open),
            ),
        );

        group
    }

    fn render_remote_chat_row(
        &self,
        peer: &DesktopRemotePeerEntry,
        chat: &RemoteChatSummary,
        is_selected: bool,
        current_ms: u64,
        cx: &Context<Self>,
    ) -> AnyElement {
        let is_editing = self
            .inline_rename
            .is_editing_target(&SidebarInlineEdit::RemoteChat {
                host_id: peer.host_id.clone(),
                chat_id: chat.chat_id.clone(),
            });

        if is_editing {
            return self.render_inline_rename_row(
                SharedString::from(format!(
                    "remote-chat-row-edit-{}-{}",
                    peer.host_id.as_str(),
                    chat.chat_id.as_str()
                )),
                format!(
                    "remote-chat-row-edit:{}:{}",
                    peer.host_id.as_str(),
                    chat.chat_id.as_str()
                ),
                3.0,
                None,
                cx,
            );
        }

        let theme = cx.theme();
        let hover_surface = theme.sidebar_hover;
        let selected_surface = theme.sidebar_selected;

        let is_menu_open = self
            .open_remote_chat_menu_id()
            .is_some_and(|(h, c)| h == &peer.host_id && c == &chat.chat_id);

        let (row_bg, row_border, action_surface) = if is_selected {
            (
                selected_surface,
                theme.sidebar_selected_border,
                selected_surface,
            )
        } else if is_menu_open {
            (hover_surface, Hsla::transparent_black(), hover_surface)
        } else {
            (
                Hsla::transparent_black(),
                Hsla::transparent_black(),
                hover_surface,
            )
        };

        let title_fg = if is_selected || is_menu_open {
            theme.fg_primary
        } else if chat.is_hibernated {
            theme.fg_muted
        } else {
            theme.fg_secondary
        };

        let hover_title_fg = theme.fg_primary;

        let row_group = SharedString::from(format!(
            "remote-chat-row-{}-{}",
            peer.host_id.as_str(),
            chat.chat_id.as_str()
        ));

        let display_title = display_chat_title(chat.display_title(), cx);
        let title_str = display_title.to_string();
        let relative = chat
            .last_activity_at_ms
            .map(|ts| format_relative_time(ts, current_ms));

        let mut title_cluster = h_stack(4.0).flex_min_w_0();

        if chat.pinned {
            title_cluster = title_cluster.child(
                div().flex().items_center().flex_shrink_0().child(
                    Icon::new(IconName::Pin)
                        .size(px(11.5))
                        .color(theme.fg_muted),
                ),
            );
        }

        if chat.parent_chat_id.is_some() {
            title_cluster = title_cluster.child(
                div()
                    .id(SharedString::from(format!(
                        "remote-chat-row-fork-{}-{}",
                        peer.host_id.as_str(),
                        chat.chat_id.as_str()
                    )))
                    .flex_shrink_0()
                    .tooltip(tooltip_text(tr!(cx, "chat.fork_tooltip")))
                    .child(
                        Icon::new(IconName::GitFork)
                            .size(px(11.5))
                            .color(theme.fg_muted),
                    ),
            );
        }

        title_cluster = title_cluster.child(
            div()
                .ellipsis()
                .text_size(px(13.0))
                .line_height(px(18.0))
                .font_weight(FontWeight::NORMAL)
                .text_color(title_fg)
                .group_hover(row_group.clone(), move |style| {
                    style.text_color(hover_title_fg)
                })
                .child(display_title),
        );

        let trailing: Option<AnyElement> = match chat.phase {
            phase if phase.is_working() => Some(
                DotPulseSpinner::new(SharedString::from(format!(
                    "remote-chat-spin-{}-{}",
                    peer.host_id.as_str(),
                    chat.chat_id.as_str()
                )))
                .into_any_element(),
            ),
            ChatPhase::AwaitingPermission => Some(
                div()
                    .size(px(6.0))
                    .rounded_full()
                    .bg(theme.warn)
                    .into_any_element(),
            ),
            _ if chat.needs_attention() => Some(
                div()
                    .size(px(6.0))
                    .rounded_full()
                    .bg(theme.warn)
                    .into_any_element(),
            ),
            _ if chat.has_unread => Some(
                div()
                    .size(px(6.0))
                    .rounded_full()
                    .bg(theme.accent)
                    .into_any_element(),
            ),
            _ => relative
                .map(|label| text_el(11.0, theme.fg_muted.opacity(0.75), label).into_any_element()),
        };

        let has_content = chat.has_content();

        let (action_slug, action_icon, action_tooltip) = if has_content {
            ("archive", IconName::Archive, tr!(cx, "chat.archive"))
        } else {
            ("close", IconName::X, tr!(cx, "chat.close_tab"))
        };

        let host_id_left = peer.host_id.clone();
        let chat_id_left = chat.chat_id.clone();
        let title_left = title_str.clone();

        let host_id_right = peer.host_id.clone();
        let chat_id_right = chat.chat_id.clone();
        let title_right = title_str;
        let hibernated = chat.is_hibernated;

        let host_id_action = peer.host_id.clone();
        let chat_id_action = chat.chat_id.clone();

        let mut row = div()
            .id(row_group.clone())
            .group(row_group.clone())
            .relative()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .w_full()
            .h(px(32.0))
            .pl(px(9.0))
            .pr(px(8.0))
            .surface(8.0, row_border, row_bg)
            .cursor_pointer();

        if !is_selected {
            row = row.hover(move |style| style.bg(hover_surface));
        }

        row = row
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    if event.click_count >= 2 {
                        cx.stop_propagation();

                        this.start_inline_rename(
                            SidebarInlineEdit::RemoteChat {
                                host_id: host_id_left.clone(),
                                chat_id: chat_id_left.clone(),
                            },
                            &title_left,
                            window,
                            cx,
                        );

                        return;
                    }

                    window.prevent_default();
                    this.remote_peers.update(cx, |rp, cx| {
                        rp.select_remote_chat(host_id_left.clone(), chat_id_left.clone(), cx);
                    });
                    this.store.update(cx, |store, cx| {
                        store.set_surface(ActiveSurface::Workspace, cx);
                    });
                    cx.emit(SidebarEvent::RemoteChatTabClicked);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, _window, cx| {
                    cx.stop_propagation();

                    this.context_menu.open(
                        SidebarContextMenu::RemoteChat {
                            host_id: host_id_right.clone(),
                            chat_id: chat_id_right.clone(),
                            display_title: title_right.clone(),
                            hibernated,
                            anchor: SidebarMenuAnchor::Cursor(
                                event.position + point(px(2.0), px(2.0)),
                            ),
                        },
                        cx,
                    );
                }),
            )
            .child(title_cluster);

        if let Some(trailing) = trailing {
            let status_el = div()
                .flex()
                .items_center()
                .justify_end()
                .pl(px(2.0))
                .flex_shrink_0()
                .when(is_menu_open, Styled::invisible)
                .group_hover(row_group.clone(), Styled::invisible)
                .child(trailing);

            row = row.child(status_el);
        }

        let action_btn = sidebar_action_icon_button(
            SharedString::from(format!(
                "remote-chat-{action_slug}-{}-{}",
                peer.host_id.as_str(),
                chat.chat_id.as_str()
            )),
            format!(
                "remote-chat-row-{action_slug}:{}:{}",
                peer.host_id.as_str(),
                chat.chat_id.as_str()
            ),
            SharedString::from(format!(
                "remote-chat-{action_slug}-btn-{}-{}",
                peer.host_id.as_str(),
                chat.chat_id.as_str()
            )),
            action_icon,
            px(13.0),
            theme,
        )
        .tooltip(tooltip_text(action_tooltip))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _event, _window, cx| {
                cx.stop_propagation();

                let cmd = if has_content {
                    RemoteCommand::ChatArchive {
                        chat_id: chat_id_action.clone(),
                    }
                } else {
                    RemoteCommand::ChatClose {
                        chat_id: chat_id_action.clone(),
                    }
                };

                this.run_remote_sidebar_command(host_id_action.clone(), cmd, cx);
            }),
        );

        row.child(
            sidebar_hover_actions_strip(
                format!(
                    "remote-chat-row-actions:{}:{}",
                    peer.host_id.as_str(),
                    chat.chat_id.as_str()
                ),
                action_surface,
                16.0,
                7.0,
                is_menu_open,
                row_group,
            )
            .child(action_btn),
        )
        .into_any_element()
    }
}
