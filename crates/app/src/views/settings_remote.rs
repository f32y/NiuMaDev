//! Settings › Remote Access panel: host config, LAN/Bonjour, Cloudflare Relay, vector QR pairing,
//! and paired mobile devices management.

use std::num::NonZeroU16;
use std::rc::Rc;
use std::time::Duration;

use gpui::prelude::FluentBuilder;
use gpui::{
    App, AppContext, Bounds, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Pixels, Render, SharedString, Styled, Subscription, Task, Window, canvas, div,
    fill, hsla, point, px, size,
};
use gpui_tokio::Tokio;
use nmd_base::FieldUpdate;
use nmd_base::id::DeviceId;
use nmd_i18n::tr;
use nmd_protocol::remote::RemoteCapabilityScopes;
use nmd_remote::HostConnectionState;
use nmd_remote_core::format_grouped_device_id;
use nmd_remote_core::protocol::{
    RemoteConnectionPath, RemoteHostConfigUpdate, RemoteHostStatus, RemotePairingMode,
    RemoteRelayStatus,
};
use nmd_ui::{
    ActiveTheme, Badge, Button, Disableable, Icon, IconName, SegmentedControl, SettingGroup,
    SettingRow, StyledExt, TextInputView, UiSize, UiTone, h_between_gap, h_stack, h_wrap, text_el,
    v_stack,
};
use qrcode::{Color, QrCode};

use crate::app_runtime::{DesktopRemoteClientManager, now_ms};
use crate::app_state::{AppState, HostTarget};
use crate::views::ShellOverlayState;
use crate::views::settings_dialog::SettingsSection;
use crate::views::settings_helpers::{
    PrefsBinder, SectionGuard, observe_settings_section, settings_group,
};
use crate::views::shell_overlays::OverlayToastExt;
use crate::views::view_helpers::{
    copy_to_clipboard_toast, remote_peer_connection_badge, remote_platform_label,
};

const QR_QUIET_ZONE_MODULES: usize = 4;

type CachedQrMatrix = Rc<(usize, Vec<Color>)>;

#[derive(Default)]
struct QrMatrixCache {
    entry: Option<(String, Option<CachedQrMatrix>)>,
}

impl QrMatrixCache {
    fn get_or_encode(&mut self, payload: &str) -> Option<CachedQrMatrix> {
        if let Some((cached_payload, matrix)) = &self.entry
            && cached_payload == payload
        {
            return matrix.clone();
        }

        let matrix = QrCode::new(payload.as_bytes()).ok().map(|code| {
            let width = code.width();
            let colors = code.to_colors();
            Rc::new((width, colors))
        });
        self.entry = Some((payload.to_string(), matrix.clone()));

        matrix
    }

    fn clear(&mut self) {
        self.entry = None;
    }
}

pub(crate) struct RemoteSettingsPanel {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    device_name_input: Entity<TextInputView>,
    lan_port_input: Entity<TextInputView>,
    lan_wss_input: Entity<TextInputView>,
    web_app_url_input: Entity<TextInputView>,
    relay_url_input: Entity<TextInputView>,
    relay_fallback_url_input: Entity<TextInputView>,
    relay_key_input: Entity<TextInputView>,
    peer_uri_input: Entity<TextInputView>,
    show_web_qr: bool,
    qr_cache: QrMatrixCache,
    status: Option<RemoteHostStatus>,
    status_task: Option<Task<()>>,
    busy: bool,
    pairing_computer_busy: bool,
    discovery_polling_manager: Option<DesktopRemoteClientManager>,
    remote_peers_rev: u64,
    inputs_initialized: bool,
    section: SectionGuard,
    _subscriptions: Vec<Subscription>,
}

impl RemoteSettingsPanel {
    pub fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let device_name_input = cx.new(|cx| TextInputView::with_rounded("", "", cx));
        let lan_port_input = cx.new(|cx| TextInputView::with_rounded("", "", cx));

        let lan_wss_input = cx.new(|cx| {
            TextInputView::with_rounded(tr!(cx, "settings.remote_lan_wss_urls_placeholder"), "", cx)
        });

        let web_app_url_input = cx.new(|cx| {
            TextInputView::with_rounded(tr!(cx, "settings.remote_web_app_url_placeholder"), "", cx)
        });

        let relay_url_input = cx.new(|cx| {
            TextInputView::with_rounded(tr!(cx, "settings.remote_relay_url_placeholder"), "", cx)
        });

        let relay_fallback_url_input = cx.new(|cx| {
            TextInputView::with_rounded(
                tr!(cx, "settings.remote_relay_fallback_url_placeholder"),
                "",
                cx,
            )
        });

        let relay_key_input = cx.new(|cx| {
            TextInputView::with_masked(tr!(cx, "settings.remote_relay_key_placeholder"), "", cx)
        });

        let peer_uri_input = cx.new(|cx| {
            TextInputView::with_rounded(
                "Paste nmd://pair?v=3&... link from another computer",
                "",
                cx,
            )
        });

        let mut subscriptions = observe_settings_section(
            &store,
            &overlays,
            SettingsSection::Remote,
            cx,
            |this, _store, cx| this.refresh_status(cx),
        );

        let remote_peers = store.read(cx).remote_peers_store().clone();
        let remote_peers_rev = remote_peers.read(cx).revision();

        subscriptions.push(cx.observe(&remote_peers, |this, rp, cx| {
            let rev = rp.read(cx).revision();
            if rev == this.remote_peers_rev {
                return;
            }
            this.remote_peers_rev = rev;
            this.notify_if_active(cx);
        }));

        Self {
            store,
            overlays,
            device_name_input,
            lan_port_input,
            lan_wss_input,
            web_app_url_input,
            relay_url_input,
            relay_fallback_url_input,
            relay_key_input,
            peer_uri_input,
            show_web_qr: false,
            qr_cache: QrMatrixCache::default(),
            status: None,
            status_task: None,
            busy: false,
            pairing_computer_busy: false,
            discovery_polling_manager: None,
            remote_peers_rev,
            inputs_initialized: false,
            section: SectionGuard::new(),
            _subscriptions: subscriptions,
        }
    }

    pub fn on_activated(&mut self, cx: &mut Context<Self>) {
        self.inputs_initialized = false;
        self.remote_peers_rev = self.store.read(cx).remote_peers_store().read(cx).revision();
        self.section.activate();
        self.start_status_poller(cx);
        self.refresh_status(cx);

        if let Some(manager) = self.store.read(cx).runtime().remote_peers() {
            manager.set_discovery_polling(true);
            self.discovery_polling_manager = Some(manager);
        }
    }

    pub fn on_deactivated(&mut self) {
        self.section.deactivate();
        self.status_task = None;
        self.qr_cache.clear();
        if let Some(manager) = self.discovery_polling_manager.take() {
            manager.set_discovery_polling(false);
        }
    }

    fn notify_if_active(&mut self, cx: &mut Context<Self>) {
        self.section.notify_if_active(cx);
    }

    fn start_status_poller(&mut self, cx: &mut Context<Self>) {
        self.section
            .start_poll(Duration::from_secs(1), cx, |this, cx| {
                if this.status_task.is_none() {
                    this.refresh_status(cx);
                }
                true
            });
    }

    fn refresh_status(&mut self, cx: &mut Context<Self>) {
        if self.busy || !self.section.is_active() {
            return;
        }

        let host = self.store.read(cx).runtime().remote_host();
        let task = Tokio::spawn(cx, async move { Some(host?.status().await) });

        self.status_task = Some(cx.spawn(async move |this, cx| {
            let next = task.await.ok().flatten();

            let _ = this.update(cx, |this, cx| {
                this.status_task = None;
                if this.status != next || next.as_ref().is_some_and(|s| s.active_pairing.is_some())
                {
                    cx.notify();
                }
                this.apply_refreshed_status(next, cx);
            });
        }));
    }

    fn apply_refreshed_status(&mut self, next: Option<RemoteHostStatus>, cx: &mut Context<Self>) {
        if self.section.is_active()
            && !self.inputs_initialized
            && let Some(ref status) = next
        {
            self.inputs_initialized = true;
            let port = status.lan_port.to_string();
            let lan_wss = status.lan_wss_urls.join(", ");
            let web_app_url = status.web_app_url.as_deref().unwrap_or("");
            let relay_url = status.relay.url.as_deref().unwrap_or("");
            let relay_fallback_url = status.relay.fallback_url.as_deref().unwrap_or("");

            for (input, value) in [
                (&self.device_name_input, status.device_name.as_str()),
                (&self.lan_port_input, port.as_str()),
                (&self.lan_wss_input, lan_wss.as_str()),
                (&self.web_app_url_input, web_app_url),
                (&self.relay_url_input, relay_url),
                (&self.relay_fallback_url_input, relay_fallback_url),
            ] {
                input.update(cx, |input, cx| input.set_value(value, cx));
            }

            let key_placeholder = if status.relay.has_access_key {
                tr!(cx, "settings.remote_relay_key_saved_placeholder")
            } else {
                tr!(cx, "settings.remote_relay_key_placeholder")
            };

            self.relay_key_input.update(cx, |input, cx| {
                input.set_value("", cx);
                input.set_placeholder(key_placeholder, cx);
            });
        }

        self.status = next;
    }

    fn apply_update(&mut self, patch: RemoteHostConfigUpdate, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }

        self.busy = true;
        self.status_task = None;
        cx.notify();

        let update_fut =
            self.store
                .read(cx)
                .runtime()
                .call_remote_host(
                    cx,
                    move |host| async move { host.update_config(patch).await },
                );

        cx.spawn(async move |this, cx| {
            let outcome = update_fut.await;

            let _ = this.update(cx, |this, cx| {
                this.busy = false;

                match outcome {
                    Ok(status) => {
                        this.inputs_initialized = false;

                        // update_config returns the status after reconciling transports.
                        this.apply_refreshed_status(Some(status), cx);
                    }
                    Err(err) => this.overlays.toast_err(err, None, cx),
                }

                this.notify_if_active(cx);
            });
        })
        .detach();
    }

    fn update_remote(
        &mut self,
        configure: impl FnOnce(&mut RemoteHostConfigUpdate),
        cx: &mut Context<Self>,
    ) {
        let mut patch = RemoteHostConfigUpdate::default();
        configure(&mut patch);
        self.apply_update(patch, cx);
    }

    fn save_device_name(&mut self, cx: &mut Context<Self>) {
        let name = self.device_name_input.read(cx).text().trim().to_string();
        if !name.is_empty() {
            self.update_remote(|p| p.device_name = Some(name), cx);
        }
    }

    fn save_lan_port(&mut self, cx: &mut Context<Self>) {
        let raw = self.lan_port_input.read(cx).text().trim().to_string();

        let Ok(port) = raw.parse::<NonZeroU16>() else {
            let msg = tr!(cx, "settings.remote_lan_port_invalid");
            self.overlays.toast_err(msg, None, cx);
            return;
        };

        self.update_remote(|p| p.lan_port = Some(port.get()), cx);
    }

    fn save_lan_wss_urls(&mut self, cx: &mut Context<Self>) {
        let urls: Vec<String> = self
            .lan_wss_input
            .read(cx)
            .text()
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(ToString::to_string)
            .collect();
        self.update_remote(|p| p.lan_wss_urls = Some(urls), cx);
    }

    fn save_web_app_url(&mut self, cx: &mut Context<Self>) {
        let raw = self.web_app_url_input.read(cx).text().trim().to_string();
        self.update_remote(
            |p| p.web_app_url = FieldUpdate::from_option((!raw.is_empty()).then_some(raw)),
            cx,
        );
    }

    fn apply_relay(&mut self, cx: &mut Context<Self>) {
        let url = self.relay_url_input.read(cx).text().trim().to_string();

        let fallback_url = self
            .relay_fallback_url_input
            .read(cx)
            .text()
            .trim()
            .to_string();

        let key = self.relay_key_input.read(cx).text().trim().to_string();

        self.update_remote(
            |p| {
                p.relay_url = FieldUpdate::from_option((!url.is_empty()).then_some(url));
                p.relay_fallback_url =
                    FieldUpdate::from_option((!fallback_url.is_empty()).then_some(fallback_url));

                p.relay_access_key = if key.is_empty() {
                    FieldUpdate::Unchanged
                } else {
                    FieldUpdate::Set(key)
                };
            },
            cx,
        );
    }

    fn start_pairing_with_mode(&mut self, mode: RemotePairingMode, cx: &mut Context<Self>) {
        let task = self
            .store
            .read(cx)
            .runtime()
            .call_remote_host(cx, move |host| async move {
                host.start_pairing_with_mode(mode).await
            });

        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| match res {
                Ok(_) => this.refresh_status(cx),
                Err(err) => this.overlays.toast_err(err, None, cx),
            });
        })
        .detach();
    }

    fn pair_computer(&mut self, cx: &mut Context<Self>) {
        if self.pairing_computer_busy {
            return;
        }

        let uri = self.peer_uri_input.read(cx).text().trim().to_string();

        if uri.is_empty() {
            return;
        }
        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            self.overlays
                .toast_err("Remote client manager is not ready", None, cx);
            return;
        };

        self.pairing_computer_busy = true;
        self.notify_if_active(cx);

        let task = Tokio::spawn(cx, async move { manager.pair_with_uri(uri).await });

        cx.spawn(async move |this, cx| {
            let outcome = task.await;

            let _ = this.update(cx, |this, cx| {
                this.pairing_computer_busy = false;

                match outcome {
                    Ok(Ok(paired)) => {
                        this.peer_uri_input
                            .update(cx, |input, cx| input.set_value("", cx));

                        let msg = if paired.mutual_accepted {
                            format!("Mutually paired with {}", paired.outbound_host.host_name)
                        } else {
                            format!("Connected to {}", paired.outbound_host.host_name)
                        };

                        this.overlays.toast_ok(msg, None, cx);
                        this.refresh_status(cx);
                    }
                    Ok(Err(err)) => this.overlays.toast_err(err.to_string(), None, cx),
                    Err(err) => this.overlays.toast_err(err.to_string(), None, cx),
                }

                this.notify_if_active(cx);
            });
        })
        .detach();
    }

    fn refresh_discovered_computers(&mut self, cx: &mut Context<Self>) {
        if let Some(manager) = self.store.read(cx).runtime().remote_peers() {
            manager.refresh_discovery();
        }
    }

    fn pair_discovered_computer(&mut self, host_id: DeviceId, cx: &mut Context<Self>) {
        if self.pairing_computer_busy {
            return;
        }

        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            self.overlays
                .toast_err("Remote client manager is not ready", None, cx);
            return;
        };

        self.pairing_computer_busy = true;
        self.notify_if_active(cx);

        let task = Tokio::spawn(
            cx,
            async move { manager.pair_discovered_peer(host_id).await },
        );

        cx.spawn(async move |this, cx| {
            let outcome = task.await;

            let _ = this.update(cx, |this, cx| {
                this.pairing_computer_busy = false;

                match outcome {
                    Ok(Ok(paired)) => {
                        let msg =
                            format!("Mutually paired with {}", paired.outbound_host.host_name);
                        this.overlays.toast_ok(msg, None, cx);
                        this.refresh_status(cx);
                    }
                    Ok(Err(err)) => this.overlays.toast_err(err.to_string(), None, cx),
                    Err(err) => this.overlays.toast_err(err.to_string(), None, cx),
                }

                this.notify_if_active(cx);
            });
        })
        .detach();
    }

    fn cancel_direct_pairing(&mut self, cx: &mut Context<Self>) {
        if let Some(manager) = self.store.read(cx).runtime().remote_peers() {
            manager.cancel_outgoing_pairing();
        }
        self.pairing_computer_busy = false;
        self.notify_if_active(cx);
    }

    fn retry_computer(&mut self, host_id: DeviceId, cx: &mut Context<Self>) {
        if let Some(manager) = self.store.read(cx).runtime().remote_peers() {
            manager.retry_peer(host_id);
        }
    }

    fn forget_computer(&mut self, host_id: DeviceId, cx: &mut Context<Self>) {
        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        let task = Tokio::spawn(cx, async move { manager.forget_peer(host_id).await });

        cx.spawn(async move |this, cx| {
            if let Ok(Err(err)) = task.await {
                let _ = this.update(cx, |this, cx| {
                    this.overlays.toast_err(err.to_string(), None, cx);
                });
            }
        })
        .detach();
    }

    fn open_computer(&mut self, host_id: DeviceId, cx: &mut Context<Self>) {
        let remote_peers = self.store.read(cx).remote_peers_store().clone();
        remote_peers.update(cx, |rp, cx| {
            rp.set_active_target(HostTarget::Remote(host_id), cx);
        });
        self.overlays.update(cx, |overlays, cx| {
            overlays.dismiss_dialogs(cx);
        });
    }

    fn toggle_device_scopes(
        &mut self,
        device_id: DeviceId,
        currently_read_only: bool,
        cx: &mut Context<Self>,
    ) {
        let next_scopes = if currently_read_only {
            RemoteCapabilityScopes::personal_default()
        } else {
            RemoteCapabilityScopes::read_only()
        };

        let fut = self
            .store
            .read(cx)
            .runtime()
            .call_remote_host(cx, move |host| async move {
                host.set_device_scopes(&device_id, next_scopes).await
            });

        cx.spawn(async move |this, cx| {
            let res = fut.await;
            let _ = this.update(cx, |this, cx| match res {
                Ok(_) => this.refresh_status(cx),
                Err(err) => this.overlays.toast_err(err, None, cx),
            });
        })
        .detach();
    }

    fn disconnect_all_inbound(&mut self, cx: &mut Context<Self>) {
        let host = self.store.read(cx).runtime().remote_host();
        let task = Tokio::spawn(cx, async move {
            host.map(|service| service.disconnect_all_inbound())
                .unwrap_or(0)
        });

        cx.spawn(async move |this, cx| {
            let count = task.await.unwrap_or(0);

            let _ = this.update(cx, |this, cx| {
                this.overlays.toast_ok(
                    format!("Disconnected {count} active remote connection(s)"),
                    None,
                    cx,
                );
                this.refresh_status(cx);
            });
        })
        .detach();
    }

    fn cancel_pairing(&mut self, cx: &mut Context<Self>) {
        let host = self.store.read(cx).runtime().remote_host();

        let cancel_task = Tokio::spawn(cx, async move {
            if let Some(host) = host {
                host.cancel_pairing();
            }
        });

        cx.spawn(async move |this, cx| {
            let _ = cancel_task.await;
            let _ = this.update(cx, |this, cx| {
                this.refresh_status(cx);
            });
        })
        .detach();
    }

    fn revoke_device(&mut self, device_id: DeviceId, cx: &mut Context<Self>) {
        let revoke_fut = self
            .store
            .read(cx)
            .runtime()
            .call_remote_host(cx, move |host| async move {
                host.revoke_device(&device_id).await
            });

        cx.spawn(async move |this, cx| {
            let res = revoke_fut.await;
            let _ = this.update(cx, |this, cx| match res {
                Ok(_) => this.refresh_status(cx),
                Err(err) => this.overlays.toast_err(err, None, cx),
            });
        })
        .detach();
    }

    fn input_save_row(
        &self,
        title: SharedString,
        input: &Entity<TextInputView>,
        width_px: f32,
        btn_id: &'static str,
        on_save: fn(&mut Self, &mut Context<Self>),
        cx: &Context<Self>,
    ) -> SettingRow {
        SettingRow::new(title).control(
            h_stack(8.0)
                .child(div().w(px(width_px)).child(input.clone()))
                .child(
                    Button::new(btn_id, tr!(cx, "settings.remote_save"))
                        .size(UiSize::Xs)
                        .secondary()
                        .disabled(self.busy)
                        .on_click(cx.listener(move |this, _event, _window, cx| on_save(this, cx))),
                ),
        )
    }

    fn copy_text(&self, text: String, cx: &mut Context<Self>) {
        let title = tr!(cx, "settings.remote_copied");
        copy_to_clipboard_toast(&self.overlays, text, title, cx);
    }
}

impl Drop for RemoteSettingsPanel {
    fn drop(&mut self) {
        if let Some(manager) = self.discovery_polling_manager.take() {
            manager.set_discovery_polling(false);
        }
    }
}

impl Render for RemoteSettingsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();

        let Some(status) = self.status.clone() else {
            return text_el(
                13.0,
                theme.fg_muted,
                tr!(cx, "settings.remote_runtime_waiting"),
            )
            .into_any_element();
        };

        let grouped_host_id = format_grouped_device_id(status.host_id.as_str());
        let raw_host_id = status.host_id.as_str().to_string();
        let panel_weak = cx.entity().downgrade();

        let bind = PrefsBinder::custom(&status, move |patch, _window, cx| {
            let _ = panel_weak.update(cx, |this, cx| this.apply_update(patch, cx));
        });

        // 1. Host group
        let host_group = settings_group! { bind, cx, title: "settings.remote_host_group";
            toggle("remote-host-enabled", enabled, "settings.remote_enable", desc: "settings.remote_enable_desc");
            row(
                SettingRow::new(tr!(cx, "settings.remote_host_id")).control(
                    h_stack(8.0)
                        .child(Badge::new(grouped_host_id).tone(UiTone::Neutral))
                        .child(
                            Button::new("remote-copy-host-id", tr!(cx, "settings.remote_copy"))
                                .size(UiSize::Xs)
                                .secondary()
                                .icon(IconName::Copy)
                                .on_click(cx.listener(move |this, _event, _window, cx| {
                                    this.copy_text(raw_host_id.clone(), cx);
                                })),
                        ),
                ),
            );
            row(self.input_save_row(
                tr!(cx, "settings.remote_device_name"), &self.device_name_input, 200.0,
                "remote-save-name", Self::save_device_name, cx,
            ));
        };

        // 2. LAN group
        let lan_chips = if status.lan_addresses.is_empty() {
            text_el(12.0, theme.fg_muted, tr!(cx, "settings.remote_lan_none"))
        } else {
            let mut row = div().flex().flex_wrap().gap(px(6.0));
            for addr in &status.lan_addresses {
                row = row.child(Badge::new(addr.clone()).tone(UiTone::Ok));
            }
            row
        };

        let lan_group = settings_group! { bind, cx, title: "settings.remote_lan_group";
            toggle("remote-lan-enabled", lan_enabled, "settings.remote_lan_enable", desc: "settings.remote_lan_enable_desc");
            row(self.input_save_row(
                tr!(cx, "settings.remote_lan_port"), &self.lan_port_input, 100.0,
                "remote-save-port", Self::save_lan_port, cx,
            ));
            toggle("remote-lan-announce", lan_announce, "settings.remote_lan_announce", desc: "settings.remote_lan_announce_desc");
            row(
                SettingRow::new(tr!(cx, "settings.remote_lan_addresses")).control(
                    h_wrap(6.0)
                        .child(lan_chips)
                        .when(status.lan_wt_active, |el| {
                            el.child(Badge::new(tr!(cx, "settings.remote_lan_wt_active")).tone(UiTone::Ok))
                        }),
                ),
            );
            row(self.input_save_row(
                tr!(cx, "settings.remote_lan_wss_urls"), &self.lan_wss_input, 260.0,
                "remote-save-lan-wss", Self::save_lan_wss_urls, cx,
            ));
            row(self.input_save_row(
                tr!(cx, "settings.remote_web_app_url"), &self.web_app_url_input, 220.0,
                "remote-save-web-url", Self::save_web_app_url, cx,
            ));
        };

        // 3. Relay Servers group (Primary + optional Fallback sharing one Access Key)
        let relay_badge = |relay_status: RemoteRelayStatus| match relay_status {
            RemoteRelayStatus::Disabled => {
                (tr!(cx, "settings.remote_relay_disabled"), UiTone::Neutral)
            }
            RemoteRelayStatus::Connecting => {
                (tr!(cx, "settings.remote_relay_connecting"), UiTone::Warn)
            }
            RemoteRelayStatus::Connected => {
                (tr!(cx, "settings.remote_relay_connected"), UiTone::Ok)
            }
            RemoteRelayStatus::Error => (tr!(cx, "settings.remote_relay_error"), UiTone::Danger),
        };
        let (relay_label, relay_tone) = relay_badge(status.relay.status);
        let (fallback_label, fallback_tone) = relay_badge(status.relay.fallback_status);

        let mut relay_group = SettingGroup::new()
            .title(tr!(cx, "settings.remote_relay_group"))
            .row(
                SettingRow::new(tr!(cx, "settings.remote_relay_url")).control(
                    h_stack(8.0)
                        .child(Badge::new(relay_label).tone(relay_tone))
                        .child(div().w(px(260.0)).child(self.relay_url_input.clone())),
                ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.remote_relay_fallback_url")).control(
                    h_stack(8.0)
                        .child(Badge::new(fallback_label).tone(fallback_tone))
                        .child(
                            div()
                                .w(px(260.0))
                                .child(self.relay_fallback_url_input.clone()),
                        ),
                ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.remote_relay_key")).control(
                    h_stack(8.0)
                        .child(div().w(px(220.0)).child(self.relay_key_input.clone()))
                        .child(
                            Button::new(
                                "remote-relay-apply",
                                tr!(cx, "settings.remote_relay_apply"),
                            )
                            .size(UiSize::Xs)
                            .secondary()
                            .disabled(self.busy)
                            .on_click(cx.listener(
                                |this, _event, _window, cx| {
                                    this.apply_relay(cx);
                                },
                            )),
                        )
                        .child(
                            Button::new(
                                "remote-relay-clear",
                                tr!(cx, "settings.remote_relay_clear"),
                            )
                            .size(UiSize::Xs)
                            .secondary()
                            .disabled(self.busy)
                            .on_click(cx.listener(
                                |this, _event, _window, cx| {
                                    this.apply_update(
                                        RemoteHostConfigUpdate {
                                            relay_url: FieldUpdate::Clear,
                                            relay_fallback_url: FieldUpdate::Clear,
                                            relay_access_key: FieldUpdate::Clear,
                                            ..RemoteHostConfigUpdate::default()
                                        },
                                        cx,
                                    );
                                },
                            )),
                        ),
                ),
            );

        let relay_error_row = |label: String| {
            div()
                .w_full()
                .min_w_0()
                .pad_xy(16.0, 8.0)
                .text_size(px(12.0))
                .text_color(theme.danger)
                .child(label)
        };

        if let Some(err) = status.relay.last_error {
            let label = if status.relay.fallback_url.is_some() {
                format!("{}: {err}", tr!(cx, "settings.remote_relay_url"))
            } else {
                err
            };

            relay_group = relay_group.row(relay_error_row(label));
        }

        if let Some(err) = status.relay.fallback_last_error {
            relay_group = relay_group.row(relay_error_row(format!(
                "{}: {err}",
                tr!(cx, "settings.remote_relay_fallback_url")
            )));
        }

        // 4. Pairing QR Code group
        let can_pair = status.enabled
            && (!status.lan_addresses.is_empty()
                || !status.lan_wss_urls.is_empty()
                || (status.relay.url.is_some() && status.relay.has_access_key));

        let pair_body = if let Some(pairing) = status.active_pairing {
            let remaining_secs = pairing.expires_at_ms.saturating_sub(now_ms()) / 1000;
            let uri = pairing.pairing_uri.clone();
            let web_url = pairing.web_pairing_url.clone();

            let qr_payload = if self.show_web_qr {
                web_url.as_deref().unwrap_or(&uri)
            } else {
                &uri
            };

            let qr_matrix = self.qr_cache.get_or_encode(qr_payload);

            let uri_copy = uri.clone();
            let web_url_copy = web_url.clone();

            h_stack(20.0)
                .w_full()
                .min_w_0()
                .pad_xy(16.0, 16.0)
                .child(render_qr_code(qr_matrix, px(188.0)))
                .child(
                    v_stack(10.0)
                        .flex_min_w_0()
                        .child(
                            h_stack(8.0)
                                .child(
                                    text_el(
                                        13.0,
                                        theme.fg_primary,
                                        tr!(
                                            cx,
                                            "settings.remote_pair_remaining",
                                            seconds = remaining_secs,
                                            attempts = pairing.remaining_attempts
                                        ),
                                    )
                                    .font_weight(FontWeight::MEDIUM),
                                )
                                .when(pairing.mode == RemotePairingMode::Mutual, |el| {
                                    el.child(Badge::new("Mutual").tone(UiTone::Accent))
                                }),
                        )
                        .child(
                            text_el(12.0, theme.fg_muted, tr!(cx, "settings.remote_pair_desc"))
                                .min_w_0(),
                        )
                        .when(web_url.is_some(), |el| {
                            let entity = cx.entity().clone();

                            el.child(
                                SegmentedControl::for_value(
                                    "remote-qr-mode",
                                    &[
                                        (false, tr!(cx, "settings.remote_pair_mode_app")),
                                        (true, tr!(cx, "settings.remote_pair_mode_web")),
                                    ],
                                    self.show_web_qr,
                                    move |next_web, _window, cx| {
                                        entity.update(cx, |this, cx| {
                                            if this.show_web_qr != next_web {
                                                this.show_web_qr = next_web;
                                                cx.notify();
                                            }
                                        });
                                    },
                                )
                                .compact(true),
                            )
                        })
                        .child(
                            h_wrap(8.0)
                                .child(
                                    Button::new(
                                        "remote-copy-pair-link",
                                        tr!(cx, "settings.remote_pair_copy_link"),
                                    )
                                    .size(UiSize::Sm)
                                    .secondary()
                                    .icon(IconName::Copy)
                                    .on_click(cx.listener(
                                        move |this, _event, _window, cx| {
                                            this.copy_text(uri_copy.clone(), cx);
                                        },
                                    )),
                                )
                                .when_some(web_url_copy, |el, url| {
                                    el.child(
                                        Button::new(
                                            "remote-copy-web-pair-link",
                                            tr!(cx, "settings.remote_pair_copy_web_link"),
                                        )
                                        .size(UiSize::Sm)
                                        .primary()
                                        .icon(IconName::Copy)
                                        .on_click(
                                            cx.listener(move |this, _event, _window, cx| {
                                                this.copy_text(url.clone(), cx);
                                            }),
                                        ),
                                    )
                                })
                                .child(
                                    Button::new(
                                        "remote-cancel-pair",
                                        tr!(cx, "settings.remote_pair_cancel"),
                                    )
                                    .size(UiSize::Sm)
                                    .secondary()
                                    .on_click(cx.listener(
                                        |this, _event, _window, cx| {
                                            this.cancel_pairing(cx);
                                        },
                                    )),
                                ),
                        ),
                )
        } else {
            div()
                .debug_selector(|| "remote-pair-idle-row".to_string())
                .flex()
                .items_center()
                .justify_between()
                .w_full()
                .min_w_0()
                .gap(px(16.0))
                .pad_xy(16.0, 12.0)
                .child(
                    text_el(12.5, theme.fg_muted, tr!(cx, "settings.remote_pair_desc"))
                        .flex_min_w_0(),
                )
                .child(
                    h_stack(8.0)
                        .debug_selector(|| "remote-show-qr-slot".to_string())
                        .flex_shrink_0()
                        .child(
                            Button::new("remote-show-qr", tr!(cx, "settings.remote_pair_show_qr"))
                                .size(UiSize::Sm)
                                .primary()
                                .disabled(!can_pair)
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.start_pairing_with_mode(
                                        RemotePairingMode::Unidirectional,
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new("remote-pair-mutual", "Pair Computer (Mutual)")
                                .size(UiSize::Sm)
                                .secondary()
                                .disabled(!can_pair)
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.start_pairing_with_mode(RemotePairingMode::Mutual, cx);
                                })),
                        ),
                )
        };

        let pair_group = SettingGroup::new()
            .title(tr!(cx, "settings.remote_pair_group"))
            .row(pair_body);

        // 5. Connected Computers (Outbound / Mutual peers)
        let mut computers_group = SettingGroup::new().title("Connected Computers").row(
            SettingRow::new("Pair with another computer").control(
                h_stack(8.0)
                    .child(div().w(px(280.0)).child(self.peer_uri_input.clone()))
                    .child(
                        Button::new("remote-connect-computer", "Connect")
                            .size(UiSize::Xs)
                            .primary()
                            .disabled(self.pairing_computer_busy)
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.pair_computer(cx);
                            })),
                    ),
            ),
        );

        let remote_peers_entity = self.store.read(cx).remote_peers_store().clone();
        let remote_peers_snapshot = remote_peers_entity.read(cx).snapshot().clone();
        let peers = &remote_peers_snapshot.peers;
        let discovered_peers = &remote_peers_snapshot.discovered_peers;
        let outgoing_pairing = &remote_peers_snapshot.outgoing_pairing;

        // 4.5 Discovered online computers on the same Relay or LAN for one-click mutual pairing
        let mut discovered_group = SettingGroup::new()
            .title("Online Computers (Relay / LAN)")
            .row(
                h_between_gap(12.0)
                    .w_full()
                    .min_w_0()
                    .pad_xy(16.0, 10.0)
                    .child(
                        text_el(
                            12.0,
                            theme.fg_muted,
                            "Other computers connected to the same Relay or local network appear here for one-click mutual pairing.",
                        )
                        .flex_min_w_0(),
                    )
                    .child(
                        Button::new("remote-refresh-discovered", "Refresh")
                            .size(UiSize::Xs)
                            .secondary()
                            .icon(IconName::RefreshCw)
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.refresh_discovered_computers(cx);
                            })),
                    ),
            );

        if let Some(pending) = outgoing_pairing {
            let sas_badge = match pending.sas_code.as_deref() {
                Some(code) => Badge::new(format!("SAS: {code}")).tone(UiTone::Accent),
                None => Badge::new("Connecting…").tone(UiTone::Warn),
            };

            discovered_group = discovered_group.row(
                h_between_gap(12.0)
                    .w_full()
                    .min_w_0()
                    .pad_xy(16.0, 10.0)
                    .child(
                        v_stack(2.0)
                            .flex_min_w_0()
                            .child(
                                text_el(
                                    12.5,
                                    theme.fg_primary,
                                    format!("Waiting for {} to approve pairing…", pending.host_name),
                                )
                                .font_weight(FontWeight::MEDIUM),
                            )
                            .child(text_el(
                                11.5,
                                theme.fg_muted,
                                "Verify the 6-digit SAS code matches on the other computer and click Approve.",
                            )),
                    )
                    .child(
                        h_stack(6.0)
                            .flex_shrink_0()
                            .child(sas_badge)
                            .child(
                                Button::new("remote-cancel-direct-pair", "Cancel")
                                    .size(UiSize::Xs)
                                    .secondary()
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.cancel_direct_pairing(cx);
                                    })),
                            ),
                    ),
            );
        }

        if discovered_peers.is_empty() {
            discovered_group = discovered_group.row(
                div()
                    .w_full()
                    .min_w_0()
                    .pad_xy(16.0, 12.0)
                    .text_size(px(12.5))
                    .text_color(theme.fg_muted)
                    .child("No unpaired online computers found on your Relay or local network."),
            );
        } else {
            let pair_busy = self.pairing_computer_busy || outgoing_pairing.is_some();

            for discovered in discovered_peers {
                let host_id = discovered.host_id.clone();
                let grouped_id = format_grouped_device_id(host_id.as_str());

                let subtitle = match discovered.platform {
                    Some(platform) => format!("{} ({grouped_id})", remote_platform_label(platform)),
                    None => grouped_id,
                };

                let mut controls = h_stack(6.0).flex_shrink_0();

                if discovered.via_lan {
                    controls = controls.child(Badge::new("LAN").tone(UiTone::Ok));
                }
                if discovered.via_relay {
                    controls = controls.child(Badge::new("Relay").tone(UiTone::Accent));
                }

                let pair_id = host_id.clone();

                controls = controls.child(
                    Button::new(
                        SharedString::from(format!("remote-direct-pair-{}", host_id.as_str())),
                        "Pair",
                    )
                    .size(UiSize::Xs)
                    .primary()
                    .disabled(pair_busy)
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.pair_discovered_computer(pair_id.clone(), cx);
                    })),
                );

                discovered_group = discovered_group.row(
                    h_between_gap(12.0)
                        .w_full()
                        .min_w_0()
                        .pad_xy(16.0, 10.0)
                        .child(
                            h_stack(10.0)
                                .flex_min_w_0()
                                .child(
                                    Icon::new(IconName::Monitor)
                                        .size(px(16.0))
                                        .color(theme.fg_muted),
                                )
                                .child(
                                    v_stack(2.0)
                                        .flex_min_w_0()
                                        .child(
                                            text_el(
                                                13.0,
                                                theme.fg_primary,
                                                discovered.name.clone(),
                                            )
                                            .font_weight(FontWeight::MEDIUM),
                                        )
                                        .child(text_el(11.5, theme.fg_muted, subtitle)),
                                ),
                        )
                        .child(controls),
                );
            }
        }

        if peers.is_empty() {
            computers_group = computers_group.row(
                div()
                    .w_full()
                    .min_w_0()
                    .pad_xy(16.0, 12.0)
                    .text_size(px(12.5))
                    .text_color(theme.fg_muted)
                    .child("No paired computers yet. Generate a mutual link on another computer and paste it above."),
            );
        } else {
            for peer in peers {
                let host_id = peer.host_id.clone();
                let grouped_id = format_grouped_device_id(peer.host_id.as_str());
                let (state_label, state_tone) =
                    remote_peer_connection_badge(&peer.connection_state);

                let platform_label = remote_platform_label(peer.platform);

                let subtitle = match &peer.connection_state {
                    HostConnectionState::Unreachable { message } if !message.is_empty() => {
                        format!("{platform_label} ({grouped_id}) · {message}")
                    }
                    HostConnectionState::VersionMismatch { host_major } => {
                        format!("{platform_label} ({grouped_id}) · protocol v{host_major}")
                    }
                    _ => format!("{platform_label} ({grouped_id})"),
                };

                let open_id = host_id.clone();
                let retry_id = host_id.clone();
                let forget_id = host_id.clone();

                let mut controls = h_stack(6.0)
                    .flex_shrink_0()
                    .child(Badge::new(state_label).tone(state_tone));

                if peer.is_mutual {
                    controls = controls.child(Badge::new("Mutual").tone(UiTone::Accent));
                }

                controls = controls
                    .child(
                        Button::new(
                            SharedString::from(format!("remote-open-peer-{}", host_id.as_str())),
                            "Open",
                        )
                        .size(UiSize::Xs)
                        .primary()
                        .on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.open_computer(open_id.clone(), cx);
                            },
                        )),
                    )
                    .child(
                        Button::new(
                            SharedString::from(format!("remote-retry-peer-{}", host_id.as_str())),
                            "Retry",
                        )
                        .size(UiSize::Xs)
                        .secondary()
                        .on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.retry_computer(retry_id.clone(), cx);
                            },
                        )),
                    )
                    .child(
                        Button::new(
                            SharedString::from(format!("remote-forget-peer-{}", host_id.as_str())),
                            "Forget",
                        )
                        .size(UiSize::Xs)
                        .secondary()
                        .icon(IconName::Trash)
                        .on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.forget_computer(forget_id.clone(), cx);
                            },
                        )),
                    );

                computers_group = computers_group.row(
                    h_between_gap(12.0)
                        .w_full()
                        .min_w_0()
                        .pad_xy(16.0, 10.0)
                        .child(
                            h_stack(10.0)
                                .flex_min_w_0()
                                .child(
                                    Icon::new(IconName::Monitor)
                                        .size(px(16.0))
                                        .color(theme.fg_muted),
                                )
                                .child(
                                    v_stack(2.0)
                                        .flex_min_w_0()
                                        .child(
                                            text_el(13.0, theme.fg_primary, peer.host_name.clone())
                                                .font_weight(FontWeight::MEDIUM),
                                        )
                                        .child(text_el(11.5, theme.fg_muted, subtitle)),
                                ),
                        )
                        .child(controls),
                );
            }
        }

        // 6. Paired Devices group (Inbound)
        let mut devices_group = SettingGroup::new().title(tr!(cx, "settings.remote_devices_group"));

        let active_inbound_count: u32 = status
            .paired_devices
            .iter()
            .map(|device| device.active_connections)
            .sum();

        if active_inbound_count > 0 {
            devices_group = devices_group.row(
                h_between_gap(12.0)
                    .w_full()
                    .min_w_0()
                    .pad_xy(16.0, 10.0)
                    .child(text_el(
                        12.0,
                        theme.fg_secondary,
                        format!("{active_inbound_count} active inbound connection(s)"),
                    ))
                    .child(
                        Button::new("remote-kill-switch-settings", "Disconnect All")
                            .size(UiSize::Xs)
                            .secondary()
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.disconnect_all_inbound(cx);
                            })),
                    ),
            );
        }

        if status.paired_devices.is_empty() {
            devices_group = devices_group.row(
                div()
                    .w_full()
                    .min_w_0()
                    .pad_xy(16.0, 12.0)
                    .text_size(px(12.5))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "settings.remote_devices_empty")),
            );
        } else {
            for device in status.paired_devices {
                let device_id = device.device_id.clone();
                let grouped_id = format_grouped_device_id(device.device_id.as_str());

                let (path_label, path_tone) = match device.connection_path {
                    RemoteConnectionPath::Lan => (tr!(cx, "settings.remote_path_lan"), UiTone::Ok),
                    RemoteConnectionPath::Relay => {
                        (tr!(cx, "settings.remote_path_relay"), UiTone::Accent)
                    }
                    RemoteConnectionPath::Offline => {
                        (tr!(cx, "settings.remote_path_offline"), UiTone::Neutral)
                    }
                };

                let platform_label = remote_platform_label(device.platform);
                let subtitle = format!("{platform_label} ({grouped_id})");

                let path_badge_text: SharedString = if device.active_connections > 1 {
                    format!("{path_label} ({})", device.active_connections).into()
                } else {
                    path_label
                };

                let mut badges = h_stack(6.0)
                    .flex_shrink_0()
                    .child(Badge::new(path_badge_text).tone(path_tone));

                if device.push_enabled {
                    badges = badges.child(
                        Badge::new(tr!(cx, "settings.remote_device_push_active"))
                            .tone(UiTone::Accent),
                    );
                }

                let is_read_only = device.scopes == RemoteCapabilityScopes::read_only();
                let scope_device_id = device_id.clone();

                badges = badges
                    .child(
                        Button::new(
                            SharedString::from(format!(
                                "remote-scope-{}",
                                device.device_id.as_str()
                            )),
                            if is_read_only {
                                "Read-Only"
                            } else {
                                "Full Access"
                            },
                        )
                        .size(UiSize::Xs)
                        .secondary()
                        .on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.toggle_device_scopes(
                                    scope_device_id.clone(),
                                    is_read_only,
                                    cx,
                                );
                            },
                        )),
                    )
                    .child(
                        Button::new(
                            SharedString::from(format!(
                                "remote-revoke-{}",
                                device.device_id.as_str()
                            )),
                            tr!(cx, "settings.remote_device_revoke"),
                        )
                        .size(UiSize::Xs)
                        .secondary()
                        .icon(IconName::Trash)
                        .on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.revoke_device(device_id.clone(), cx);
                            },
                        )),
                    );

                devices_group = devices_group.row(
                    h_between_gap(12.0)
                        .w_full()
                        .min_w_0()
                        .pad_xy(16.0, 10.0)
                        .child(
                            h_stack(10.0)
                                .flex_min_w_0()
                                .child(
                                    Icon::new(IconName::Monitor)
                                        .size(px(16.0))
                                        .color(theme.fg_muted),
                                )
                                .child(
                                    v_stack(2.0)
                                        .flex_min_w_0()
                                        .child(
                                            text_el(13.0, theme.fg_primary, device.name)
                                                .font_weight(FontWeight::MEDIUM),
                                        )
                                        .child(text_el(11.5, theme.fg_muted, subtitle)),
                                ),
                        )
                        .child(badges),
                );
            }
        }

        v_stack(16.0)
            .w_full()
            .min_w_0()
            .child(host_group)
            .child(lan_group)
            .child(relay_group)
            .child(pair_group)
            .child(discovered_group)
            .child(computers_group)
            .child(devices_group)
            .into_any_element()
    }
}

/// Renders a crisp vector QR code on a solid white canvas with 4-module quiet zone.
fn render_qr_code(matrix: Option<CachedQrMatrix>, side: Pixels) -> impl IntoElement {
    div()
        .w(side)
        .h(side)
        .flex_shrink_0()
        .rounded(px(10.0))
        .overflow_hidden()
        .bg(hsla(0.0, 0.0, 1.0, 1.0))
        .child(
            canvas(
                move |_bounds, _window, _cx| matrix.clone(),
                move |bounds: Bounds<Pixels>, data, window: &mut Window, _cx: &mut App| {
                    window.paint_quad(fill(bounds, hsla(0.0, 0.0, 1.0, 1.0)));

                    let Some(matrix) = data else {
                        return;
                    };

                    let (width, colors) = matrix.as_ref();
                    let width = *width;

                    let total_modules = (width + QR_QUIET_ZONE_MODULES * 2) as f32;
                    let module_px = f32::from(bounds.size.width.min(bounds.size.height)) / total_modules;
                    let dark = hsla(0.0, 0.0, 0.06, 1.0);

                    for y in 0..width {
                        let mut x = 0;

                        while x < width {
                            if colors[y * width + x] != Color::Dark {
                                x += 1;
                                continue;
                            }

                            let run_start = x;

                            while x < width && colors[y * width + x] == Color::Dark {
                                x += 1;
                            }

                            let run_len = (x - run_start) as f32;

                            let quad_bounds = Bounds::new(
                                point(
                                    bounds.origin.x
                                        + px((run_start + QR_QUIET_ZONE_MODULES) as f32 * module_px),
                                    bounds.origin.y
                                        + px((y + QR_QUIET_ZONE_MODULES) as f32 * module_px),
                                ),
                                size(px(run_len * module_px + 0.35), px(module_px + 0.35)),
                            );
                            window.paint_quad(fill(quad_bounds, dark));
                        }
                    }
                },
            )
            .size_full(),
        )
}
