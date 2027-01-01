//! Isolated sidebar footer button for switching between the local computer and paired remote
//! computers, showing live inbound connections and a one-click disconnect Kill Switch.
//!
//! Subscribes only to `RemotePeersStore` and skips redraws whenever the popover is closed and
//! the rendered trigger summary is unchanged.

use std::time::Duration;

use gpui::{
    AnyElement, Context, Entity, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use gpui_tokio::Tokio;
use nmd_base::id::DeviceId;
use nmd_ui::{
    ActiveTheme, Badge, Button, Divider, HoverPopoverController, HoverPopoverFrame, Icon, IconName,
    StyledExt, Theme, UiSize, UiTone, h_between_gap, h_stack, text_el, trunc_text, v_stack,
    wrap_hover_popover,
};

use crate::app_state::{ActiveSurface, AppState, HostTarget, RemotePeersStore};
use crate::views::ShellOverlayState;
use crate::views::settings_dialog::SettingsSection;
use crate::views::view_helpers::remote_peer_connection_badge;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TriggerSummary {
    visible: bool,
    targeting_remote: bool,
    has_active: bool,
    discovered_count: usize,
}

pub(super) struct SidebarRemotePeersButton {
    store: Entity<AppState>,
    remote_peers: Entity<RemotePeersStore>,
    overlays: Entity<ShellOverlayState>,
    last_revision: u64,
    last_summary: TriggerSummary,
    popover: HoverPopoverController,
    _subscriptions: Vec<Subscription>,
}

impl SidebarRemotePeersButton {
    pub(super) fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let remote_peers = store.read(cx).remote_peers_store().clone();

        let (last_revision, last_summary) = {
            let rp = remote_peers.read(cx);
            (rp.revision(), compute_trigger_summary(rp))
        };

        let store_sub = cx.observe(&remote_peers, |this, rp, cx| {
            let rp_ref = rp.read(cx);
            let rev = rp_ref.revision();

            if rev == this.last_revision {
                return;
            }

            this.last_revision = rev;
            let next_summary = compute_trigger_summary(rp_ref);
            let summary_changed = next_summary != this.last_summary;
            this.last_summary = next_summary;

            if summary_changed || this.popover.is_mounted() {
                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());

        Self {
            store,
            remote_peers,
            overlays,
            last_revision,
            last_summary,
            popover: HoverPopoverController::new(
                Duration::ZERO,
                HoverPopoverFrame::DEFAULT_CLOSE_DELAY,
            ),
            _subscriptions: vec![store_sub, theme_sub],
        }
    }

    fn open_remote_settings(&mut self, cx: &mut Context<Self>) {
        self.popover.close_immediately(cx);
        self.overlays.update(cx, |overlays, cx| {
            overlays.open_settings_section(SettingsSection::Remote, cx);
        });
    }

    fn select_target(&mut self, target: HostTarget, cx: &mut Context<Self>) {
        self.popover.close_immediately(cx);
        self.remote_peers.update(cx, |rp, cx| {
            rp.set_active_target(target, cx);
        });
        self.store.update(cx, |store, cx| {
            store.set_surface(ActiveSurface::Workspace, cx);
        });
    }

    fn disconnect_all_inbound(&mut self, cx: &mut Context<Self>) {
        let manager = self.store.read(cx).runtime().remote_peers();

        if let Some(manager) = manager {
            Tokio::spawn(cx, async move {
                let _ = manager.disconnect_all_inbound().await;
            })
            .detach();
        }

        self.popover.close_immediately(cx);
    }

    fn render_popover_body(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let rp = self.remote_peers.read(cx);
        let snap = rp.snapshot();
        let active_target = rp.active_target().clone();
        let hover_bg = theme.sidebar_hover;

        let mut frame = HoverPopoverFrame::new(
            "sidebar-remote-peers-popover",
            "sidebar-remote-peers-popover-body",
        )
        .header_left(
            text_el(12.0, theme.fg_primary, "Remote Computers").font_weight(FontWeight::SEMIBOLD),
        )
        .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
            this.popover
                .on_popover_hover(*hovered, |v| &mut v.popover, cx);
        }));

        // Machine Switcher section
        let is_local = active_target == HostTarget::Local;

        let local_row = h_between_gap(8.0)
            .id("remote-switch-local")
            .w_full()
            .px(px(8.0))
            .py(px(6.0))
            .rounded(px(6.0))
            .cursor_pointer()
            .bg(if is_local {
                theme.sidebar_selected
            } else {
                Hsla::transparent_black()
            })
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(|this, _ev, _window, cx| {
                this.select_target(HostTarget::Local, cx);
            }))
            .child(
                h_stack(6.0)
                    .child(
                        Icon::new(IconName::Monitor)
                            .size(px(13.0))
                            .color(if is_local {
                                theme.accent
                            } else {
                                theme.fg_muted
                            }),
                    )
                    .child(text_el(12.5, theme.fg_primary, "This Computer")),
            )
            .child(Badge::new("Local").tone(if is_local {
                UiTone::Accent
            } else {
                UiTone::Neutral
            }));

        let mut switcher_col = v_stack(4.0).child(local_row);

        for peer in &snap.peers {
            let host_id: DeviceId = peer.host_id.clone();
            let is_selected = active_target == HostTarget::Remote(host_id.clone());
            let (badge_label, badge_tone) = remote_peer_connection_badge(&peer.connection_state);

            let row =
                h_between_gap(8.0)
                    .id(SharedString::from(format!(
                        "remote-switch-{}",
                        host_id.as_str()
                    )))
                    .w_full()
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .bg(if is_selected {
                        theme.sidebar_selected
                    } else {
                        Hsla::transparent_black()
                    })
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.select_target(HostTarget::Remote(host_id.clone()), cx);
                    }))
                    .child(
                        h_stack(6.0)
                            .flex_min_w_0()
                            .child(Icon::new(IconName::Monitor).size(px(13.0)).color(
                                if is_selected {
                                    theme.accent
                                } else {
                                    theme.fg_secondary
                                },
                            ))
                            .child(trunc_text(12.5, theme.fg_primary, peer.host_name.clone())),
                    )
                    .child(Badge::new(badge_label).tone(badge_tone));

            switcher_col = switcher_col.child(row);
        }

        frame = frame.child(switcher_col);

        if !snap.discovered_peers.is_empty() {
            let count = snap.discovered_peers.len();

            let label = if count == 1 {
                "1 online computer available to pair".to_string()
            } else {
                format!("{count} online computers available to pair")
            };

            frame = frame.child(Divider::horizontal()).child(
                h_between_gap(8.0)
                    .w_full()
                    .child(text_el(11.5, theme.fg_muted, label).flex_min_w_0())
                    .child(
                        Button::new("remote-pair-discovered-shortcut", "Pair")
                            .size(UiSize::Xs)
                            .primary()
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.open_remote_settings(cx);
                            })),
                    ),
            );
        }

        // Active inbound connections & one-click Kill Switch
        if !snap.inbound.connected_devices.is_empty() {
            let names: Vec<&str> = snap
                .inbound
                .connected_devices
                .iter()
                .map(|d| d.name.as_str())
                .collect();

            frame = frame.child(Divider::horizontal()).child(
                v_stack(6.0)
                    .child(
                        text_el(
                            11.5,
                            theme.fg_muted,
                            format!("Active inbound: {}", names.join(", ")),
                        )
                        .font_weight(FontWeight::MEDIUM),
                    )
                    .child(
                        Button::new("remote-kill-switch-btn", "Disconnect All Inbound")
                            .size(UiSize::Xs)
                            .secondary()
                            .icon(IconName::X)
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.disconnect_all_inbound(cx);
                            })),
                    ),
            );
        }

        frame = frame.child(Divider::horizontal()).child(
            Button::new("remote-open-settings-btn", "Manage Remote Computers")
                .size(UiSize::Xs)
                .secondary()
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.open_remote_settings(cx);
                })),
        );

        frame.into_any_element()
    }
}

impl Render for SidebarRemotePeersButton {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.last_summary.visible {
            return div().into_any_element();
        }

        let theme = cx.theme();
        let hover_surface = theme.sidebar_hover;
        let fg_primary = theme.fg_primary;

        let icon_color = if self.last_summary.targeting_remote {
            theme.accent
        } else if self.last_summary.has_active {
            theme.ok
        } else {
            theme.fg_muted
        };

        let btn_group = SharedString::new_static("nav-remote-peers-btn");

        let trigger = div()
            .id("nav-remote-peers")
            .debug_selector(|| "nav-remote-peers".to_string())
            .group(btn_group.clone())
            .relative()
            .flex()
            .items_center()
            .justify_center()
            .size(px(32.0))
            .rounded(px(8.0))
            .bg(if self.last_summary.targeting_remote {
                theme.sidebar_selected
            } else {
                Hsla::transparent_black()
            })
            .cursor_pointer()
            .hover(move |style| style.bg(hover_surface))
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                let _ = this
                    .popover
                    .on_trigger_hover(*hovered, |v| &mut v.popover, cx);
            }))
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.open_remote_settings(cx);
            }))
            .child(self.popover.bounds_probe())
            .child(
                Icon::new(IconName::Monitor)
                    .size(px(15.0))
                    .color(icon_color)
                    .group_hover_color(btn_group, fg_primary),
            );

        let popover = self.popover.mount_state().map(|mount| {
            let body = self.render_popover_body(cx);
            mount.render_above_right("sidebar-remote-peers-popover-anim", px(8.0), body)
        });

        wrap_hover_popover(trigger, popover).into_any_element()
    }
}

fn compute_trigger_summary(rp: &RemotePeersStore) -> TriggerSummary {
    let snap = rp.snapshot();
    let has_online_peer = snap.peers.iter().any(|p| p.connection_state.is_online());
    let has_inbound = !snap.inbound.connected_devices.is_empty();
    let discovered_count = snap.discovered_peers.len();
    let targeting_remote = matches!(rp.active_target(), HostTarget::Remote(_));
    let visible = !snap.peers.is_empty() || has_inbound || discovered_count > 0 || targeting_remote;

    TriggerSummary {
        visible,
        targeting_remote,
        has_active: has_online_peer || has_inbound,
        discovered_count,
    }
}
