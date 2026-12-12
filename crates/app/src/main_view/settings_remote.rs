//! Settings › Remote Access panel: host config, LAN/Bonjour, Cloudflare Relay, vector QR pairing,
//! and paired mobile devices management.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::prelude::FluentBuilder;
use gpui::{
    App, AppContext, Bounds, ClipboardItem, Context, Entity, FontWeight, InteractiveElement,
    IntoElement, ParentElement, Pixels, Render, SharedString, Styled, Subscription, Task, Window,
    canvas, div, fill, hsla, point, px, size,
};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::id::DeviceId;
use nmd_protocol::remote::{
    RemoteConnectionPath, RemoteDevicePlatform, RemoteHostConfigPatch, RemoteHostStatus,
    RemoteRelayStatus,
};
use nmd_remote_core::format_grouped_device_id;
use nmd_ui::{
    ActiveTheme, Badge, Button, Disableable, Icon, IconName, Selectable, SettingGroup, SettingRow,
    TextInputView, Theme, ToastTone, ToggleSwitch, UiSize, UiTone,
};
use qrcode::{Color, QrCode};

use super::ShellOverlayState;
use crate::app_store::AppStore;

const QR_QUIET_ZONE_MODULES: usize = 4;

pub(crate) struct RemoteSettingsPanel {
    store: Entity<AppStore>,
    overlays: Entity<ShellOverlayState>,
    device_name_input: Entity<TextInputView>,
    lan_port_input: Entity<TextInputView>,
    lan_wss_input: Entity<TextInputView>,
    web_app_url_input: Entity<TextInputView>,
    relay_url_input: Entity<TextInputView>,
    relay_key_input: Entity<TextInputView>,
    show_web_qr: bool,
    status: Option<RemoteHostStatus>,
    busy: bool,
    inputs_hydrated: bool,
    poll_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl RemoteSettingsPanel {
    pub fn new(
        store: Entity<AppStore>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let device_name_input = cx.new(|cx| TextInputView::new(cx).rounded_rect());
        let lan_port_input = cx.new(|cx| TextInputView::new(cx).rounded_rect());

        let lan_wss_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(tr!(cx, "settings.remote_lan_wss_urls_placeholder"))
        });

        let web_app_url_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(tr!(cx, "settings.remote_web_app_url_placeholder"))
        });

        let relay_url_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(tr!(cx, "settings.remote_relay_url_placeholder"))
        });

        let relay_key_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .masked(true)
                .placeholder(tr!(cx, "settings.remote_relay_key_placeholder"))
        });

        let store_sub = cx.observe(&store, |this, _store, cx| {
            this.refresh_status(cx);
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

        Self {
            store,
            overlays,
            device_name_input,
            lan_port_input,
            lan_wss_input,
            web_app_url_input,
            relay_url_input,
            relay_key_input,
            show_web_qr: false,
            status: None,
            busy: false,
            inputs_hydrated: false,
            poll_task: None,
            _subscriptions: vec![store_sub, theme_sub, locale_sub],
        }
    }

    pub fn on_activated(&mut self, cx: &mut Context<Self>) {
        self.inputs_hydrated = false;

        self.refresh_status(cx);
        self.start_status_poller(cx);
    }

    pub fn on_deactivated(&mut self) {
        self.poll_task = None;
    }

    fn start_status_poller(&mut self, cx: &mut Context<Self>) {
        self.poll_task = Some(cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;

                let keep_going = weak
                    .update(cx, |this, cx| {
                        this.refresh_status(cx);
                    })
                    .is_ok();

                if !keep_going {
                    break;
                }
            }
        }));
    }

    fn refresh_status(&mut self, cx: &mut Context<Self>) {
        let next = self.store.read(cx).bridge().remote_host_status();

        if let Some(ref status) = next
            && !self.inputs_hydrated
        {
            self.inputs_hydrated = true;

            let name = status.device_name.clone();
            let port = status.lan_port.to_string();
            let lan_wss = status.lan_wss_urls.join(", ");
            let web_app_url = status.web_app_url.clone().unwrap_or_default();
            let relay_url = status.relay.url.clone().unwrap_or_default();
            let has_key = status.relay.has_access_key;

            self.device_name_input
                .update(cx, |input, cx| input.set_value(&name, cx));

            self.lan_port_input
                .update(cx, |input, cx| input.set_value(&port, cx));

            self.lan_wss_input
                .update(cx, |input, cx| input.set_value(&lan_wss, cx));

            self.web_app_url_input
                .update(cx, |input, cx| input.set_value(&web_app_url, cx));

            self.relay_url_input
                .update(cx, |input, cx| input.set_value(&relay_url, cx));

            let key_placeholder = if has_key {
                tr!(cx, "settings.remote_relay_key_saved_placeholder")
            } else {
                tr!(cx, "settings.remote_relay_key_placeholder")
            };

            self.relay_key_input.update(cx, |input, cx| {
                input.set_value("", cx);
                input.set_placeholder(key_placeholder, cx);
            });
        }

        if self.status != next {
            self.status = next;

            cx.notify();
        } else if self
            .status
            .as_ref()
            .is_some_and(|s| s.active_pairing.is_some())
        {
            cx.notify();
        }
    }

    fn apply_patch(&mut self, patch: RemoteHostConfigPatch, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }

        self.busy = true;

        cx.notify();

        let bridge = self.store.read(cx).bridge().clone();
        let entity = cx.entity().downgrade();

        bridge.update_remote_config(patch, cx, move |outcome, cx| {
            let _ = entity.update(cx, |this, cx| {
                this.busy = false;

                match outcome {
                    Ok(status) => {
                        this.status = Some(status);
                        this.inputs_hydrated = false;

                        this.refresh_status(cx);
                    }
                    Err(err) => {
                        this.overlays.update(cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Error,
                                SharedString::from(err),
                                None,
                                cx,
                            );
                        });

                        cx.notify();
                    }
                }
            });
        });
    }

    fn save_device_name(&mut self, cx: &mut Context<Self>) {
        let name = self.device_name_input.read(cx).text().trim().to_string();

        if name.is_empty() {
            return;
        }

        self.apply_patch(
            RemoteHostConfigPatch {
                device_name: Some(name),
                ..RemoteHostConfigPatch::default()
            },
            cx,
        );
    }

    fn save_lan_port(&mut self, cx: &mut Context<Self>) {
        let raw = self.lan_port_input.read(cx).text().trim().to_string();

        let Ok(port) = raw.parse::<u16>() else {
            self.overlays.update(cx, |overlays, cx| {
                overlays.push_toast(
                    ToastTone::Error,
                    SharedString::from("Invalid port (1–65535)"),
                    None,
                    cx,
                );
            });

            return;
        };

        self.apply_patch(
            RemoteHostConfigPatch {
                lan_port: Some(port),
                ..RemoteHostConfigPatch::default()
            },
            cx,
        );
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

        self.apply_patch(
            RemoteHostConfigPatch {
                lan_wss_urls: Some(urls),
                ..RemoteHostConfigPatch::default()
            },
            cx,
        );
    }

    fn save_web_app_url(&mut self, cx: &mut Context<Self>) {
        let raw = self.web_app_url_input.read(cx).text().trim().to_string();

        self.apply_patch(
            RemoteHostConfigPatch {
                web_app_url: Some((!raw.is_empty()).then_some(raw)),
                ..RemoteHostConfigPatch::default()
            },
            cx,
        );
    }

    fn apply_relay(&mut self, cx: &mut Context<Self>) {
        let url = self.relay_url_input.read(cx).text().trim().to_string();
        let key = self.relay_key_input.read(cx).text().trim().to_string();

        let patch = RemoteHostConfigPatch {
            relay_url: Some((!url.is_empty()).then_some(url)),
            relay_access_key: (!key.is_empty()).then_some(Some(key)),
            ..RemoteHostConfigPatch::default()
        };

        self.apply_patch(patch, cx);
    }

    fn start_pairing(&mut self, cx: &mut Context<Self>) {
        match self.store.read(cx).bridge().start_remote_pairing() {
            Ok(_) => {
                self.refresh_status(cx);
            }
            Err(err) => {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(ToastTone::Error, SharedString::from(err), None, cx);
                });
            }
        }
    }

    fn cancel_pairing(&mut self, cx: &mut Context<Self>) {
        self.store.read(cx).bridge().cancel_remote_pairing();
        self.refresh_status(cx);
    }

    fn revoke_device(&mut self, device_id: DeviceId, cx: &mut Context<Self>) {
        match self
            .store
            .read(cx)
            .bridge()
            .revoke_remote_device(&device_id)
        {
            Ok(_) => {
                self.refresh_status(cx);
            }
            Err(err) => {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(ToastTone::Error, SharedString::from(err), None, cx);
                });
            }
        }
    }

    fn copy_text(&self, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));

        self.overlays.update(cx, |overlays, cx| {
            overlays.push_toast(
                ToastTone::Success,
                tr!(cx, "settings.remote_copied"),
                None,
                cx,
            );
        });
    }

    #[cfg(test)]
    pub(crate) fn set_status_for_test(&mut self, status: RemoteHostStatus, cx: &mut Context<Self>) {
        self.status = Some(status);

        cx.notify();
    }
}

impl Render for RemoteSettingsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();

        let Some(status) = self.status.clone() else {
            return div()
                .text_size(px(13.0))
                .text_color(theme.fg_muted)
                .child(tr!(cx, "settings.remote_runtime_waiting"))
                .into_any_element();
        };

        let grouped_host_id = format_grouped_device_id(status.host_id.as_str());
        let raw_host_id = status.host_id.as_str().to_string();

        // 1. Host group
        let host_group = SettingGroup::new()
            .title(tr!(cx, "settings.remote_host_group"))
            .row(
                SettingRow::new(tr!(cx, "settings.remote_enable"))
                    .description(tr!(cx, "settings.remote_enable_desc"))
                    .control(
                        ToggleSwitch::new("remote-host-enabled", status.enabled).on_toggle(
                            cx.listener(|this, &checked, _window, cx| {
                                this.apply_patch(
                                    RemoteHostConfigPatch {
                                        enabled: Some(checked),
                                        ..RemoteHostConfigPatch::default()
                                    },
                                    cx,
                                );
                            }),
                        ),
                    ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.remote_host_id")).control(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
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
            )
            .row(
                SettingRow::new(tr!(cx, "settings.remote_device_name")).control(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(div().w(px(200.0)).child(self.device_name_input.clone()))
                        .child(
                            Button::new("remote-save-name", tr!(cx, "settings.remote_save"))
                                .size(UiSize::Xs)
                                .secondary()
                                .disabled(self.busy)
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.save_device_name(cx);
                                })),
                        ),
                ),
            );

        // 2. LAN group
        let lan_chips = if status.lan_addresses.is_empty() {
            div()
                .text_size(px(12.0))
                .text_color(theme.fg_muted)
                .child(tr!(cx, "settings.remote_lan_none"))
        } else {
            let mut row = div().flex().flex_wrap().gap(px(6.0));

            for addr in &status.lan_addresses {
                row = row.child(Badge::new(addr.clone()).tone(UiTone::Ok));
            }

            row
        };

        let lan_group = SettingGroup::new()
            .title(tr!(cx, "settings.remote_lan_group"))
            .row(
                SettingRow::new(tr!(cx, "settings.remote_lan_enable"))
                    .description(tr!(cx, "settings.remote_lan_enable_desc"))
                    .control(
                        ToggleSwitch::new("remote-lan-enabled", status.lan_enabled).on_toggle(
                            cx.listener(|this, &checked, _window, cx| {
                                this.apply_patch(
                                    RemoteHostConfigPatch {
                                        lan_enabled: Some(checked),
                                        ..RemoteHostConfigPatch::default()
                                    },
                                    cx,
                                );
                            }),
                        ),
                    ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.remote_lan_port")).control(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(div().w(px(100.0)).child(self.lan_port_input.clone()))
                        .child(
                            Button::new("remote-save-port", tr!(cx, "settings.remote_save"))
                                .size(UiSize::Xs)
                                .secondary()
                                .disabled(self.busy)
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.save_lan_port(cx);
                                })),
                        ),
                ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.remote_lan_announce"))
                    .description(tr!(cx, "settings.remote_lan_announce_desc"))
                    .control(
                        ToggleSwitch::new("remote-lan-announce", status.lan_announce).on_toggle(
                            cx.listener(|this, &checked, _window, cx| {
                                this.apply_patch(
                                    RemoteHostConfigPatch {
                                        lan_announce: Some(checked),
                                        ..RemoteHostConfigPatch::default()
                                    },
                                    cx,
                                );
                            }),
                        ),
                    ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.remote_lan_addresses")).control(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.0))
                        .child(lan_chips)
                        .when(status.lan_wt_active, |el| {
                            el.child(
                                Badge::new(tr!(cx, "settings.remote_lan_wt_active"))
                                    .tone(UiTone::Ok),
                            )
                        }),
                ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.remote_lan_wss_urls")).control(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(div().w(px(260.0)).child(self.lan_wss_input.clone()))
                        .child(
                            Button::new("remote-save-lan-wss", tr!(cx, "settings.remote_save"))
                                .size(UiSize::Xs)
                                .secondary()
                                .disabled(self.busy)
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.save_lan_wss_urls(cx);
                                })),
                        ),
                ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.remote_web_app_url")).control(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(div().w(px(220.0)).child(self.web_app_url_input.clone()))
                        .child(
                            Button::new("remote-save-web-url", tr!(cx, "settings.remote_save"))
                                .size(UiSize::Xs)
                                .secondary()
                                .disabled(self.busy)
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.save_web_app_url(cx);
                                })),
                        ),
                ),
            );

        // 3. Cloudflare Relay group
        let (relay_label, relay_tone) = match status.relay.status {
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

        let mut relay_group = SettingGroup::new()
            .title(tr!(cx, "settings.remote_relay_group"))
            .row(
                SettingRow::new(tr!(cx, "settings.remote_relay_url")).control(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(Badge::new(relay_label).tone(relay_tone))
                        .child(div().w(px(260.0)).child(self.relay_url_input.clone())),
                ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.remote_relay_key")).control(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(div().w(px(220.0)).child(self.relay_key_input.clone()))
                        .child(
                            Button::new(
                                "remote-relay-apply",
                                tr!(cx, "settings.remote_relay_apply"),
                            )
                            .size(UiSize::Xs)
                            .primary()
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
                                    this.apply_patch(
                                        RemoteHostConfigPatch {
                                            relay_url: Some(None),
                                            relay_access_key: Some(None),
                                            ..RemoteHostConfigPatch::default()
                                        },
                                        cx,
                                    );
                                },
                            )),
                        ),
                ),
            );

        if let Some(err) = status.relay.last_error {
            relay_group = relay_group.row(
                div()
                    .w_full()
                    .min_w_0()
                    .px(px(16.0))
                    .py(px(8.0))
                    .text_size(px(12.0))
                    .text_color(theme.danger)
                    .child(err),
            );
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

            let uri_copy = uri.clone();
            let web_url_copy = web_url.clone();

            div()
                .flex()
                .items_center()
                .w_full()
                .min_w_0()
                .gap(px(20.0))
                .px(px(16.0))
                .py(px(16.0))
                .child(render_qr_code(qr_payload, px(188.0)))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.fg_primary)
                                .child(tr!(
                                    cx,
                                    "settings.remote_pair_remaining",
                                    seconds = remaining_secs,
                                    attempts = pairing.remaining_attempts
                                )),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .text_size(px(12.0))
                                .text_color(theme.fg_muted)
                                .child(tr!(cx, "settings.remote_pair_desc")),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    Button::new(
                                        "remote-qr-mode-app",
                                        tr!(cx, "settings.remote_pair_mode_app"),
                                    )
                                    .size(UiSize::Xs)
                                    .selected(!self.show_web_qr)
                                    .on_click(cx.listener(
                                        |this, _event, _window, cx| {
                                            this.show_web_qr = false;

                                            cx.notify();
                                        },
                                    )),
                                )
                                .when(web_url.is_some(), |el| {
                                    el.child(
                                        Button::new(
                                            "remote-qr-mode-web",
                                            tr!(cx, "settings.remote_pair_mode_web"),
                                        )
                                        .size(UiSize::Xs)
                                        .selected(self.show_web_qr)
                                        .on_click(
                                            cx.listener(|this, _event, _window, cx| {
                                                this.show_web_qr = true;

                                                cx.notify();
                                            }),
                                        ),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(8.0))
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
                .px(px(16.0))
                .py(px(12.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(12.5))
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "settings.remote_pair_desc")),
                )
                .child(
                    div()
                        .debug_selector(|| "remote-show-qr-slot".to_string())
                        .flex_shrink_0()
                        .child(
                            Button::new("remote-show-qr", tr!(cx, "settings.remote_pair_show_qr"))
                                .size(UiSize::Sm)
                                .primary()
                                .disabled(!can_pair)
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.start_pairing(cx);
                                })),
                        ),
                )
        };

        let pair_group = SettingGroup::new()
            .title(tr!(cx, "settings.remote_pair_group"))
            .row(pair_body);

        // 5. Paired Devices group
        let mut devices_group = SettingGroup::new().title(tr!(cx, "settings.remote_devices_group"));

        if status.paired_devices.is_empty() {
            devices_group = devices_group.row(
                div()
                    .w_full()
                    .min_w_0()
                    .px(px(16.0))
                    .py(px(12.0))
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

                let platform_label = platform_display(device.platform);
                let subtitle = format!("{platform_label} · {grouped_id}");

                let path_badge_text: SharedString = if device.active_connections > 1 {
                    format!("{path_label} · {}", device.active_connections).into()
                } else {
                    path_label
                };

                let mut badges = div()
                    .flex()
                    .items_center()
                    .flex_shrink_0()
                    .gap(px(6.0))
                    .child(Badge::new(path_badge_text).tone(path_tone));

                if device.push_enabled {
                    badges = badges.child(
                        Badge::new(tr!(cx, "settings.remote_device_push_active"))
                            .tone(UiTone::Accent),
                    );
                }

                badges = badges.child(
                    Button::new(
                        SharedString::from(format!("remote-revoke-{}", device.device_id.as_str())),
                        tr!(cx, "settings.remote_device_revoke"),
                    )
                    .size(UiSize::Xs)
                    .secondary()
                    .icon(IconName::Trash)
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.revoke_device(device_id.clone(), cx);
                    })),
                );

                devices_group = devices_group.row(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .w_full()
                        .min_w_0()
                        .gap(px(12.0))
                        .px(px(16.0))
                        .py(px(10.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .flex_1()
                                .min_w_0()
                                .gap(px(10.0))
                                .child(
                                    Icon::new(IconName::Monitor)
                                        .size(px(16.0))
                                        .color(theme.fg_muted),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .flex_1()
                                        .min_w_0()
                                        .gap(px(2.0))
                                        .child(
                                            div()
                                                .text_size(px(13.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(theme.fg_primary)
                                                .child(device.name),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .text_color(theme.fg_muted)
                                                .child(subtitle),
                                        ),
                                ),
                        )
                        .child(badges),
                );
            }
        }

        div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .gap(px(16.0))
            .child(host_group)
            .child(lan_group)
            .child(relay_group)
            .child(pair_group)
            .child(devices_group)
            .into_any_element()
    }
}

/// Renders a crisp vector QR code on a solid white canvas with 4-module quiet zone.
fn render_qr_code(payload: &str, side: Pixels) -> impl IntoElement {
    let matrix = QrCode::new(payload.as_bytes()).ok().map(|code| {
        let width = code.width();
        let colors = code.to_colors();

        (width, colors)
    });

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

                    let Some((width, colors)) = data else {
                        return;
                    };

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

fn platform_display(platform: RemoteDevicePlatform) -> &'static str {
    match platform {
        RemoteDevicePlatform::Ios => "iOS",
        RemoteDevicePlatform::Ipados => "iPadOS",
        RemoteDevicePlatform::Macos => "macOS",
        RemoteDevicePlatform::Windows => "Windows",
        RemoteDevicePlatform::Linux => "Linux",
        RemoteDevicePlatform::Web => "Web",
        RemoteDevicePlatform::Other => "Device",
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
