//! Settings › Remote Access panel: host config, LAN/Bonjour, Cloudflare Relay, vector QR pairing,
//! and paired mobile devices management.

use std::rc::Rc;
use std::time::Duration;

use gpui::prelude::FluentBuilder;
use gpui::{
    App, AppContext, Bounds, ClipboardItem, Context, Entity, FontWeight, InteractiveElement,
    IntoElement, ParentElement, Pixels, Render, SharedString, Styled, Subscription, Task, Window,
    canvas, div, fill, hsla, point, px, size,
};
use nmd_base::FieldPatch;
use nmd_base::id::DeviceId;
use nmd_i18n::{UiLocale, tr};
use nmd_remote_core::format_grouped_device_id;
use nmd_remote_core::protocol::{
    RemoteConnectionPath, RemoteDevicePlatform, RemoteHostConfigPatch, RemoteHostStatus,
    RemoteRelayStatus,
};
use nmd_ui::{
    ActiveTheme, Badge, Button, Disableable, Icon, IconName, Selectable, SettingGroup, SettingRow,
    TextInputView, Theme, ToastTone, ToggleSwitch, UiSize, UiTone,
};
use qrcode::{Color, QrCode};

use super::ShellOverlayState;
use super::settings_helpers::OverlayToastExt;
use crate::app_runtime::now_ms;
use crate::app_state::AppState;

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
    show_web_qr: bool,
    qr_cache: QrMatrixCache,
    status: Option<RemoteHostStatus>,
    status_task: Option<Task<()>>,
    busy: bool,
    inputs_hydrated: bool,
    poll_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl RemoteSettingsPanel {
    pub fn new(
        store: Entity<AppState>,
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

        let relay_fallback_url_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(tr!(cx, "settings.remote_relay_fallback_url_placeholder"))
        });

        let relay_key_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .masked(true)
                .placeholder(tr!(cx, "settings.remote_relay_key_placeholder"))
        });

        let mut last_data_revision = store.read(cx).settings_revision();

        let store_sub = cx.observe(&store, move |this, store, cx| {
            if !this
                .overlays
                .read(cx)
                .is_settings_section_active(super::settings_dialog::SettingsSection::Remote)
            {
                return;
            }

            let data_rev = store.read(cx).settings_revision();

            if data_rev == last_data_revision {
                return;
            }

            last_data_revision = data_rev;

            this.refresh_status(cx);
        });

        let theme_sub = cx.observe_global::<Theme>(Self::notify_if_active);
        let locale_sub = cx.observe_global::<UiLocale>(Self::notify_if_active);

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
            show_web_qr: false,
            qr_cache: QrMatrixCache::default(),
            status: None,
            status_task: None,
            busy: false,
            inputs_hydrated: false,
            poll_task: None,
            _subscriptions: vec![store_sub, theme_sub, locale_sub],
        }
    }

    pub fn on_activated(&mut self, cx: &mut Context<Self>) {
        self.inputs_hydrated = false;

        self.start_status_poller(cx);
        self.refresh_status(cx);
    }

    pub fn on_deactivated(&mut self) {
        self.poll_task = None;
        self.status_task = None;

        self.qr_cache.clear();
    }

    fn notify_if_active(&mut self, cx: &mut Context<Self>) {
        if self.poll_task.is_some() {
            cx.notify();
        }
    }

    fn start_status_poller(&mut self, cx: &mut Context<Self>) {
        self.poll_task = Some(cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;

                let keep_going = weak
                    .update(cx, |this, cx| {
                        if this.status_task.is_none() {
                            this.refresh_status(cx);
                        }
                    })
                    .is_ok();

                if !keep_going {
                    break;
                }
            }
        }));
    }

    fn refresh_status(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.poll_task.is_none() {
            return;
        }

        let task = self.store.read(cx).runtime().remote_host_status(cx);

        self.status_task = Some(cx.spawn(async move |this, cx| {
            let next = task.await;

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
        if self.poll_task.is_some()
            && !self.inputs_hydrated
            && let Some(ref status) = next
        {
            self.inputs_hydrated = true;

            let name = status.device_name.clone();
            let port = status.lan_port.to_string();
            let lan_wss = status.lan_wss_urls.join(", ");
            let web_app_url = status.web_app_url.clone().unwrap_or_default();
            let relay_url = status.relay.url.clone().unwrap_or_default();
            let relay_fallback_url = status.relay.fallback_url.clone().unwrap_or_default();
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

            self.relay_fallback_url_input
                .update(cx, |input, cx| input.set_value(&relay_fallback_url, cx));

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

        self.status = next;
    }

    fn apply_patch(&mut self, patch: RemoteHostConfigPatch, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }

        self.busy = true;
        self.status_task = None;

        cx.notify();

        let bridge = self.store.read(cx).runtime().clone();
        let entity = cx.entity().downgrade();

        bridge.update_remote_config(patch, cx, move |outcome, cx| {
            let _ = entity.update(cx, |this, cx| {
                this.busy = false;

                match outcome {
                    Ok(status) => {
                        this.inputs_hydrated = false;

                        // update_config returns the status after reconciling transports.
                        this.apply_refreshed_status(Some(status), cx);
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
                    }
                }

                this.notify_if_active(cx);
            });
        });
    }

    fn patch_remote(
        &mut self,
        configure: impl FnOnce(&mut RemoteHostConfigPatch),
        cx: &mut Context<Self>,
    ) {
        let mut patch = RemoteHostConfigPatch::default();

        configure(&mut patch);

        self.apply_patch(patch, cx);
    }

    fn save_device_name(&mut self, cx: &mut Context<Self>) {
        let name = self.device_name_input.read(cx).text().trim().to_string();

        if !name.is_empty() {
            self.patch_remote(|p| p.device_name = Some(name), cx);
        }
    }

    fn save_lan_port(&mut self, cx: &mut Context<Self>) {
        let raw = self.lan_port_input.read(cx).text().trim().to_string();

        let Ok(port) = raw.parse::<u16>() else {
            self.overlays.toast_err("Invalid port (1–65535)", None, cx);

            return;
        };

        self.patch_remote(|p| p.lan_port = Some(port), cx);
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

        self.patch_remote(|p| p.lan_wss_urls = Some(urls), cx);
    }

    fn save_web_app_url(&mut self, cx: &mut Context<Self>) {
        let raw = self.web_app_url_input.read(cx).text().trim().to_string();

        self.patch_remote(
            |p| p.web_app_url = FieldPatch::from_option((!raw.is_empty()).then_some(raw)),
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

        self.patch_remote(
            |p| {
                p.relay_url = FieldPatch::from_option((!url.is_empty()).then_some(url));

                p.relay_fallback_url =
                    FieldPatch::from_option((!fallback_url.is_empty()).then_some(fallback_url));

                p.relay_access_key = if key.is_empty() {
                    FieldPatch::Unchanged
                } else {
                    FieldPatch::Set(key)
                };
            },
            cx,
        );
    }

    fn start_pairing(&mut self, cx: &mut Context<Self>) {
        let task = self.store.read(cx).runtime().start_remote_pairing(cx);

        cx.spawn(async move |this, cx| {
            let res = task.await;

            let _ = this.update(cx, |this, cx| match res {
                Ok(_) => this.refresh_status(cx),
                Err(err) => this.overlays.toast_err(err, None, cx),
            });
        })
        .detach();
    }

    fn cancel_pairing(&mut self, cx: &mut Context<Self>) {
        let cancel_fut = self.store.read(cx).runtime().cancel_remote_pairing(cx);

        cx.spawn(async move |this, cx| {
            cancel_fut.await;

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
            .revoke_remote_device(&device_id, cx);

        cx.spawn(async move |this, cx| {
            let res = revoke_fut.await;

            let _ = this.update(cx, |this, cx| match res {
                Ok(_) => this.refresh_status(cx),
                Err(err) => this.overlays.toast_err(err, None, cx),
            });
        })
        .detach();
    }

    fn toggle_patch_row(
        &self,
        id: &'static str,
        title: SharedString,
        description: SharedString,
        checked: bool,
        set_field: fn(&mut RemoteHostConfigPatch, bool),
        cx: &Context<Self>,
    ) -> SettingRow {
        SettingRow::new(title).description(description).control(
            ToggleSwitch::new(id, checked).on_toggle(cx.listener(
                move |this, &checked, _window, cx| {
                    this.patch_remote(|p| set_field(p, checked), cx);
                },
            )),
        )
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
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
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
        self.status_task = None;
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
            .row(self.toggle_patch_row(
                "remote-host-enabled",
                tr!(cx, "settings.remote_enable"),
                tr!(cx, "settings.remote_enable_desc"),
                status.enabled,
                |p, checked| p.enabled = Some(checked),
                cx,
            ))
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
            .row(self.input_save_row(
                tr!(cx, "settings.remote_device_name"),
                &self.device_name_input,
                200.0,
                "remote-save-name",
                Self::save_device_name,
                cx,
            ));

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
            .row(self.toggle_patch_row(
                "remote-lan-enabled",
                tr!(cx, "settings.remote_lan_enable"),
                tr!(cx, "settings.remote_lan_enable_desc"),
                status.lan_enabled,
                |p, checked| p.lan_enabled = Some(checked),
                cx,
            ))
            .row(self.input_save_row(
                tr!(cx, "settings.remote_lan_port"),
                &self.lan_port_input,
                100.0,
                "remote-save-port",
                Self::save_lan_port,
                cx,
            ))
            .row(self.toggle_patch_row(
                "remote-lan-announce",
                tr!(cx, "settings.remote_lan_announce"),
                tr!(cx, "settings.remote_lan_announce_desc"),
                status.lan_announce,
                |p, checked| p.lan_announce = Some(checked),
                cx,
            ))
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
            .row(self.input_save_row(
                tr!(cx, "settings.remote_lan_wss_urls"),
                &self.lan_wss_input,
                260.0,
                "remote-save-lan-wss",
                Self::save_lan_wss_urls,
                cx,
            ))
            .row(self.input_save_row(
                tr!(cx, "settings.remote_web_app_url"),
                &self.web_app_url_input,
                220.0,
                "remote-save-web-url",
                Self::save_web_app_url,
                cx,
            ));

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
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(Badge::new(relay_label).tone(relay_tone))
                        .child(div().w(px(260.0)).child(self.relay_url_input.clone())),
                ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.remote_relay_fallback_url")).control(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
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
                                            relay_url: FieldPatch::Clear,
                                            relay_fallback_url: FieldPatch::Clear,
                                            relay_access_key: FieldPatch::Clear,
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
            let label = if status.relay.fallback_url.is_some() {
                format!("{}: {err}", tr!(cx, "settings.remote_relay_url"))
            } else {
                err
            };

            relay_group = relay_group.row(
                div()
                    .w_full()
                    .min_w_0()
                    .px(px(16.0))
                    .py(px(8.0))
                    .text_size(px(12.0))
                    .text_color(theme.danger)
                    .child(label),
            );
        }

        if let Some(err) = status.relay.fallback_last_error {
            let label = format!("{}: {err}", tr!(cx, "settings.remote_relay_fallback_url"));

            relay_group = relay_group.row(
                div()
                    .w_full()
                    .min_w_0()
                    .px(px(16.0))
                    .py(px(8.0))
                    .text_size(px(12.0))
                    .text_color(theme.danger)
                    .child(label),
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

            let qr_matrix = self.qr_cache.get_or_encode(qr_payload);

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
                .child(render_qr_code(qr_matrix, px(188.0)))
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
                                            if this.show_web_qr {
                                                this.show_web_qr = false;

                                                cx.notify();
                                            }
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
                                                if !this.show_web_qr {
                                                    this.show_web_qr = true;

                                                    cx.notify();
                                                }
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

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use gpui::TestAppContext;
    use tempfile::TempDir;

    use crate::app_runtime::AppRuntime;
    use crate::views::settings_dialog::SettingsSection;
    use crate::views::test_support::{
        init_test_app, mount_main_view, pump_until, wait_for_runtime,
    };

    #[gpui::test]
    async fn remote_settings_save_replaces_pending_refresh_and_close_stops_polling(
        cx: &mut TestAppContext,
    ) {
        init_test_app(cx);

        let dir = TempDir::new().expect("temp dir");
        let runtime = AppRuntime::open_in_memory(dir.path()).expect("in-memory runtime");
        let (view, visual_cx) = mount_main_view(runtime.clone(), cx);

        wait_for_runtime(&runtime, visual_cx).await;

        let (overlays, dialog) = view.read_with(visual_cx, |v, _| {
            (v.overlays().clone(), v.settings_dialog().clone())
        });

        overlays.update(visual_cx, |o, cx| o.open_settings(cx));

        let panel = dialog.update(visual_cx, |d, cx| {
            d.set_section_for_test(SettingsSection::Remote, cx);

            d.remote_panel_for_test().clone()
        });

        panel.update(visual_cx, |panel, cx| {
            panel.refresh_status(cx);

            assert!(panel.status_task.is_some());

            panel
                .device_name_input
                .update(cx, |i, cx| i.set_value("  Test host  ", cx));

            panel.save_device_name(cx);

            assert!(panel.busy && panel.status_task.is_none());
        });

        assert!(pump_until(visual_cx, |cx| panel.read_with(cx, |p, _| !p.busy)).await);

        panel.update(visual_cx, |panel, cx| {
            assert_eq!(panel.status.as_ref().unwrap().device_name, "Test host");
            assert_eq!(panel.device_name_input.read(cx).text(), "Test host");
            assert!(panel.status_task.is_none());

            panel.refresh_status(cx);
        });

        overlays.update(visual_cx, |o, cx| o.dismiss_dialogs(cx));

        panel.read_with(visual_cx, |panel, _| {
            assert!(panel.poll_task.is_none() && panel.status_task.is_none());
        });
    }

    #[test]
    fn qr_matrix_cache_reuses_rc_for_same_payload_and_recomputes_on_change() {
        let mut cache = super::QrMatrixCache::default();

        let first = cache
            .get_or_encode("niumadev://pair?token=abc")
            .expect("valid QR payload");

        let second = cache
            .get_or_encode("niumadev://pair?token=abc")
            .expect("cached QR payload");

        assert!(Rc::ptr_eq(&first, &second));

        let third = cache
            .get_or_encode("https://example.com/pair?token=xyz")
            .expect("updated QR payload");

        assert!(!Rc::ptr_eq(&first, &third));

        cache.clear();

        let fourth = cache
            .get_or_encode("https://example.com/pair?token=xyz")
            .expect("recomputed after clear");

        assert!(!Rc::ptr_eq(&third, &fourth));
    }
}
