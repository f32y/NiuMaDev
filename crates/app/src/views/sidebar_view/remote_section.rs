//! Native sidebar rendering for paired remote computers' workspaces and chats.
//!
//! Renders each paired remote computer directly below local `Workspaces` using the exact same
//! collapsible folder and chat-row grammar so selecting any remote chat opens in the standard
//! `WorkspaceView` on the right without a separate remote UI shell.

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, Context, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};
use gpui_tokio::Tokio;
use nmd_base::id::{ChatId, DeviceId, ProviderId, WorkspaceId};
use nmd_i18n::tr;
use nmd_protocol::chat::ChatPhase;
use nmd_protocol::workspace::ChatType;
use nmd_remote_core::protocol::{RemoteChatSummary, RemoteWorkspaceSummary};
use nmd_ui::{
    ActiveTheme, Badge, Button, CollapsibleReveal, Divider, DotPulseSpinner, Icon, IconName,
    ProviderIcon, StyledExt, UiSize, h_between_gap, h_stack, text_el, tooltip_text, trunc_text,
    v_flex, v_stack,
};

use crate::app_runtime::DesktopRemotePeerEntry;
use crate::app_state::{ActiveSurface, HostTarget, display_chat_title, format_relative_time};
use crate::utils::resolve_provider_logo;
use crate::views::shell_overlays::OverlayToastExt;
use crate::views::sidebar_view::row_chrome::{
    sidebar_action_icon_button, sidebar_hover_actions_strip,
};
use crate::views::sidebar_view::{SidebarEvent, SidebarView, WORKSPACE_TAB_BODY_INDENT};
use crate::views::view_helpers::remote_peer_connection_badge;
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

impl SidebarView {
    pub(super) fn is_remote_target_active(&self) -> bool {
        matches!(self.remote_active_target, HostTarget::Remote(_))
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
        let rp = self.remote_peers.read(cx);
        let snap = rp.snapshot();

        if snap.peers.is_empty() {
            return Vec::new();
        }

        let selected_remote = if self.last_slice.active_surface == ActiveSurface::Workspace
            && matches!(rp.active_target(), HostTarget::Remote(_))
        {
            rp.selected_remote_chat().cloned()
        } else {
            None
        };

        let mut sections = Vec::with_capacity(snap.peers.len());

        for peer in &snap.peers {
            sections.push(
                self.render_remote_peer_section(peer, selected_remote.as_ref(), current_ms, cx)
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
        let (badge_label, badge_tone) = remote_peer_connection_badge(&peer.connection_state);

        let toggle_key = host_key.clone();
        let header_id =
            SharedString::from(format!("sidebar-remote-host-{}", peer.host_id.as_str()));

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
            .child(Badge::new(badge_label).tone(badge_tone));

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
            let default_provider = peer
                .providers
                .iter()
                .find(|p| p.enabled)
                .or_else(|| peer.providers.first())
                .map(|p| p.id.clone());

            for ws in &peer.workspaces {
                body = body.child(self.render_remote_workspace_group(
                    peer,
                    ws,
                    default_provider.as_ref(),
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
        default_provider: Option<&ProviderId>,
        selected_remote: Option<&(DeviceId, ChatId)>,
        current_ms: u64,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let ws_key = remote_ws_disclosure_key(&peer.host_id, &workspace.id);
        let is_open = self.disclosures.is_open(&ws_key);
        let is_mounted = self.disclosures.is_mounted(&ws_key);
        let initial_open = self.disclosures.initial_open(&ws_key);

        let ws_group = SharedString::from(format!(
            "remote-ws-row-{}-{}",
            peer.host_id.as_str(),
            workspace.id.as_str()
        ));

        let hover_surface = theme.sidebar_hover;
        let base_fg = theme.fg_muted;
        let hover_fg = theme.fg_secondary;

        let ws_icon = WorkspaceIcon::new(workspace.temporary, false)
            .open(is_open)
            .size(px(16.0))
            .color(base_fg)
            .group_hover_color(ws_group.clone(), hover_fg)
            .cutout_bg(theme.bg_frame)
            .cutout_group_hover_bg(ws_group.clone(), hover_surface);

        let toggle_key = ws_key.clone();

        let mut header_row = div()
            .id(ws_group.clone())
            .group(ws_group.clone())
            .relative()
            .flex()
            .items_center()
            .justify_between()
            .w_full()
            .h(px(32.0))
            .rounded(px(8.0))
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
                            .text_color(base_fg)
                            .group_hover(ws_group.clone(), move |style| style.text_color(hover_fg))
                            .child(workspace.name.clone()),
                    ),
            );

        if let Some(provider_id) = default_provider
            && peer.connection_state.is_online()
        {
            let host_id = peer.host_id.clone();
            let ws_id = workspace.id.clone();
            let provider_id = provider_id.clone();

            let add_btn = sidebar_action_icon_button(
                SharedString::from(format!(
                    "remote-ws-add-chat-{}-{}",
                    host_id.as_str(),
                    ws_id.as_str()
                )),
                format!("remote-ws-add-chat:{}:{}", host_id.as_str(), ws_id.as_str()),
                SharedString::from(format!(
                    "remote-ws-add-btn-{}-{}",
                    host_id.as_str(),
                    ws_id.as_str()
                )),
                IconName::Plus,
                px(14.0),
                theme,
            )
            .tooltip(tooltip_text(tr!(cx, "nav.new_chat")))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _ev, _window, cx| {
                    cx.stop_propagation();

                    this.create_remote_workspace_chat(
                        host_id.clone(),
                        ws_id.clone(),
                        provider_id.clone(),
                        cx,
                    );
                }),
            );

            header_row = header_row.child(
                sidebar_hover_actions_strip(
                    format!(
                        "remote-ws-actions:{}:{}",
                        peer.host_id.as_str(),
                        workspace.id.as_str()
                    ),
                    hover_surface,
                    18.0,
                    7.0,
                    false,
                    ws_group,
                )
                .child(add_btn),
            );
        }

        let mut group = v_flex().child(header_row);

        if !is_mounted {
            return group;
        }

        let chats: Vec<&RemoteChatSummary> = peer
            .chats
            .iter()
            .filter(|chat| {
                chat.workspace_id == workspace.id
                    && chat.chat_type == ChatType::Main
                    && chat.parent_chat_id.is_none()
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
    ) -> impl IntoElement {
        let theme = cx.theme();
        let hover_surface = theme.sidebar_hover;
        let selected_surface = theme.sidebar_selected;

        let (row_bg, row_border) = if is_selected {
            (selected_surface, theme.sidebar_selected_border)
        } else {
            (Hsla::transparent_black(), Hsla::transparent_black())
        };

        let title_fg = if is_selected {
            theme.fg_primary
        } else if chat.is_hibernated {
            theme.fg_muted
        } else {
            theme.fg_secondary
        };

        let provider_logo = peer
            .providers
            .iter()
            .find(|p| p.id == chat.provider_id)
            .and_then(|p| resolve_provider_logo(Some(p.provider_type), Some(p.name.as_str())));

        let display_title = display_chat_title(&chat.title, cx);
        let relative =
            (chat.updated_at_ms > 0).then(|| format_relative_time(chat.updated_at_ms, current_ms));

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

        let host_id = peer.host_id.clone();
        let chat_id = chat.chat_id.clone();

        let row_id = SharedString::from(format!(
            "remote-chat-row-{}-{}",
            peer.host_id.as_str(),
            chat.chat_id.as_str()
        ));

        let mut row =
            div()
                .id(row_id)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .w_full()
                .h(px(32.0))
                .pl(px(9.0))
                .pr(px(8.0))
                .surface(8.0, row_border, row_bg)
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _ev, _window, cx| {
                        this.remote_peers.update(cx, |rp, cx| {
                            rp.select_remote_chat(host_id.clone(), chat_id.clone(), cx);
                        });
                        this.store.update(cx, |store, cx| {
                            store.set_surface(ActiveSurface::Workspace, cx);
                        });
                        cx.emit(SidebarEvent::RemoteChatTabClicked);
                    }),
                )
                .child(
                    h_stack(7.0)
                        .flex_min_w_0()
                        .child(ProviderIcon::new(provider_logo).size(px(13.0)).color(
                            if is_selected {
                                theme.fg_primary
                            } else {
                                theme.fg_muted
                            },
                        ))
                        .child(trunc_text(13.0, title_fg, display_title)),
                );

        if !is_selected {
            row = row.hover(move |style| style.bg(hover_surface));
        }

        if let Some(trailing) = trailing {
            row = row.child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .pl(px(2.0))
                    .flex_shrink_0()
                    .child(trailing),
            );
        }

        row
    }
}
