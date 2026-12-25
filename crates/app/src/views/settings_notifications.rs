//! `Settings -> Notifications` panel for desktop alerts and mobile push Do Not Disturb schedules.

use gpui::prelude::FluentBuilder;
use gpui::{
    App, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, SharedString, Styled, Subscription, Window,
    div, px,
};
use nmd_i18n::{UiLocale, tr};
use nmd_platform::timezone::resolve_local_timezone;
use nmd_protocol::remote::{
    DEFAULT_QUIET_HOURS_END_MINUTE, DEFAULT_QUIET_HOURS_START_MINUTE, MINUTES_PER_DAY,
    MobilePushQuietHours, MobilePushQuietHoursPatch, QUIET_HOURS_WEEKDAYS_ALL,
    QUIET_HOURS_WEEKDAYS_WEEKENDS, QUIET_HOURS_WEEKDAYS_WORKDAYS, format_time_of_day,
    parse_time_of_day,
};
use nmd_remote::push_sender::is_quiet_hours_active_now;
use nmd_remote_core::protocol::RemoteHostStatus;
use nmd_storage::preferences::AppPreferencesPatch;
use nmd_ui::{
    ActiveTheme, Badge, Button, Disableable, Selectable, SettingGroup, SettingRow, TextInputEvent,
    TextInputView, Theme, ToggleSwitch, UiSize, UiTone,
};

use super::ShellOverlayState;
use super::settings_dialog::SettingsSection;
use super::settings_helpers::SettingsBinder;
use crate::app_state::AppState;

pub(super) enum NotificationsPanelEvent {
    OpenRemoteSettings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QuietTimeSlot {
    Start = 0,
    End = 1,
}

impl QuietTimeSlot {
    const ALL: [Self; 2] = [Self::Start, Self::End];

    const fn index(self) -> usize {
        self as usize
    }

    const fn default_minute(self) -> u16 {
        match self {
            Self::Start => DEFAULT_QUIET_HOURS_START_MINUTE,
            Self::End => DEFAULT_QUIET_HOURS_END_MINUTE,
        }
    }

    const fn debug_id(self) -> &'static str {
        match self {
            Self::Start => "settings-notify-quiet-start",
            Self::End => "settings-notify-quiet-end",
        }
    }

    const fn read_minute(self, quiet_hours: MobilePushQuietHours) -> u16 {
        match self {
            Self::Start => quiet_hours.start_minute,
            Self::End => quiet_hours.end_minute,
        }
    }

    fn patch_minute(self, minute: u16) -> MobilePushQuietHoursPatch {
        match self {
            Self::Start => MobilePushQuietHoursPatch {
                start_minute: Some(minute),
                ..MobilePushQuietHoursPatch::default()
            },
            Self::End => MobilePushQuietHoursPatch {
                end_minute: Some(minute),
                ..MobilePushQuietHoursPatch::default()
            },
        }
    }
}

struct QuietTimeSlotState {
    input: Entity<TextInputView>,
    blur_sub: Option<Subscription>,
    last_synced: u16,
    invalid: bool,
}

const WEEKDAY_KEYS: [(u8, &str, &str); 7] = [
    (
        0,
        "settings-notify-weekday-mon",
        "settings.notify_weekday_mon",
    ),
    (
        1,
        "settings-notify-weekday-tue",
        "settings.notify_weekday_tue",
    ),
    (
        2,
        "settings-notify-weekday-wed",
        "settings.notify_weekday_wed",
    ),
    (
        3,
        "settings-notify-weekday-thu",
        "settings.notify_weekday_thu",
    ),
    (
        4,
        "settings-notify-weekday-fri",
        "settings.notify_weekday_fri",
    ),
    (
        5,
        "settings-notify-weekday-sat",
        "settings.notify_weekday_sat",
    ),
    (
        6,
        "settings-notify-weekday-sun",
        "settings.notify_weekday_sun",
    ),
];

pub(crate) struct NotificationsSettingsPanel {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    focus_handle: FocusHandle,
    local_timezone: String,
    local_timezone_loaded: bool,
    remote_status: Option<RemoteHostStatus>,
    last_settings_revision: u64,
    time_slots: [QuietTimeSlotState; 2],
    pending_restore_focus: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<NotificationsPanelEvent> for NotificationsSettingsPanel {}

impl Focusable for NotificationsSettingsPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl NotificationsSettingsPanel {
    pub fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_quiet_hours = store.read(cx).preferences().notify_mobile_push_quiet_hours;

        let time_slots = QuietTimeSlot::ALL.map(|slot| {
            let initial = slot.read_minute(initial_quiet_hours);

            let input = cx.new(|cx| {
                TextInputView::new(cx)
                    .rounded_rect()
                    .height(UiSize::Sm.height())
                    .placeholder(format_time_of_day(slot.default_minute()))
                    .value(format_time_of_day(initial))
            });

            QuietTimeSlotState {
                input,
                blur_sub: None,
                last_synced: initial,
                invalid: false,
            }
        });

        let last_settings_revision = store.read(cx).settings_revision();

        let store_sub = cx.observe(&store, |this, store, cx| {
            if !this
                .overlays
                .read(cx)
                .is_settings_section_active(SettingsSection::Notifications)
            {
                return;
            }

            let settings_rev = store.read(cx).settings_revision();

            if settings_rev == this.last_settings_revision {
                return;
            }

            this.last_settings_revision = settings_rev;
            this.sync_time_inputs_from_store(cx);
            cx.notify();
        });
        let mut subscriptions = vec![store_sub];

        for slot in QuietTimeSlot::ALL {
            subscriptions.push(cx.subscribe(
                &time_slots[slot.index()].input,
                move |this, _input, event, cx| match event {
                    TextInputEvent::Changed(value) => {
                        this.handle_time_input_changed(slot, value, cx)
                    }
                    TextInputEvent::Submit(_) => this.commit_time_input(slot, cx),
                    TextInputEvent::Escape => {
                        this.revert_time_input(slot, cx);
                        this.pending_restore_focus = true;
                        cx.notify();
                    }
                },
            ));
        }

        subscriptions.push(cx.observe_global::<Theme>(Self::notify_if_active));
        subscriptions.push(cx.observe_global::<UiLocale>(Self::notify_if_active));

        Self {
            store,
            overlays,
            focus_handle: cx.focus_handle(),
            local_timezone: String::new(),
            local_timezone_loaded: false,
            remote_status: None,
            last_settings_revision,
            time_slots,
            pending_restore_focus: false,
            _subscriptions: subscriptions,
        }
    }

    pub fn on_activated(&mut self, cx: &mut Context<Self>) {
        self.last_settings_revision = self.store.read(cx).settings_revision();
        self.sync_time_inputs_from_store(cx);
        self.refresh_remote_status(cx);
        self.ensure_local_timezone_loaded(cx);
    }

    fn ensure_local_timezone_loaded(&mut self, cx: &mut Context<Self>) {
        if self.local_timezone_loaded {
            return;
        }

        self.local_timezone_loaded = true;

        cx.spawn(async move |this, cx| {
            let tz = cx
                .background_spawn(async move { resolve_local_timezone() })
                .await;

            let _ = this.update(cx, |this, cx| {
                if this.local_timezone != tz {
                    this.local_timezone = tz;
                    this.notify_if_active(cx);
                }
            });
        })
        .detach();
    }

    pub fn flush_pending_saves(&mut self, cx: &mut Context<Self>) {
        for slot in QuietTimeSlot::ALL {
            self.commit_time_input(slot, cx);
        }
    }

    fn notify_if_active(&mut self, cx: &mut Context<Self>) {
        if self
            .overlays
            .read(cx)
            .is_settings_section_active(SettingsSection::Notifications)
        {
            cx.notify();
        }
    }

    fn refresh_remote_status(&mut self, cx: &mut Context<Self>) {
        let task = self.store.read(cx).runtime().remote_host_status(cx);

        cx.spawn(async move |this, cx| {
            let status = task.await;

            let _ = this.update(cx, |this, cx| {
                if this
                    .overlays
                    .read(cx)
                    .is_settings_section_active(SettingsSection::Notifications)
                    && this.remote_status != status
                {
                    this.remote_status = status;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn sync_time_inputs_from_store(&mut self, cx: &mut Context<Self>) {
        let quiet_hours = self
            .store
            .read(cx)
            .preferences()
            .notify_mobile_push_quiet_hours;

        for slot in QuietTimeSlot::ALL {
            let target = slot.read_minute(quiet_hours);
            let state = &mut self.time_slots[slot.index()];

            if state.last_synced != target {
                state.last_synced = target;
                state.invalid = false;
                let expected = format_time_of_day(target);

                if state.input.read(cx).text().trim() != expected {
                    state
                        .input
                        .update(cx, |input, cx| input.set_value(&expected, cx));
                }
            }
        }
    }

    fn handle_time_input_changed(
        &mut self,
        slot: QuietTimeSlot,
        raw: &str,
        cx: &mut Context<Self>,
    ) {
        if let Some(minute) = parse_time_of_day(raw) {
            let state = &mut self.time_slots[slot.index()];
            let cleared_invalid = state.invalid;
            state.invalid = false;
            state.last_synced = minute;
            self.patch_quiet_hours(slot.patch_minute(minute), cx);

            if cleared_invalid {
                cx.notify();
            }
        } else {
            let state = &mut self.time_slots[slot.index()];
            if !state.invalid {
                state.invalid = true;
                cx.notify();
            }
        }
    }

    fn commit_time_input(&mut self, slot: QuietTimeSlot, cx: &mut Context<Self>) {
        let current = slot.read_minute(
            self.store
                .read(cx)
                .preferences()
                .notify_mobile_push_quiet_hours,
        );

        let raw = self.time_slots[slot.index()]
            .input
            .read(cx)
            .text()
            .to_string();
        let target = parse_time_of_day(&raw).unwrap_or(current);
        let state = &mut self.time_slots[slot.index()];
        let cleared_invalid = state.invalid;
        state.invalid = false;
        state.last_synced = target;
        let normalized = format_time_of_day(target);

        if state.input.read(cx).text() != normalized {
            state
                .input
                .update(cx, |input, cx| input.set_value(&normalized, cx));
        }

        if target != current {
            self.patch_quiet_hours(slot.patch_minute(target), cx);
        } else if cleared_invalid {
            cx.notify();
        }
    }

    fn revert_time_input(&mut self, slot: QuietTimeSlot, cx: &mut Context<Self>) {
        let current = slot.read_minute(
            self.store
                .read(cx)
                .preferences()
                .notify_mobile_push_quiet_hours,
        );

        let state = &mut self.time_slots[slot.index()];
        state.invalid = false;
        state.last_synced = current;
        let formatted = format_time_of_day(current);

        if state.input.read(cx).text() != formatted {
            state
                .input
                .update(cx, |input, cx| input.set_value(&formatted, cx));
        }
    }

    fn step_time_slot(&mut self, slot: QuietTimeSlot, delta_minutes: i32, cx: &mut Context<Self>) {
        let current = slot.read_minute(
            self.store
                .read(cx)
                .preferences()
                .notify_mobile_push_quiet_hours,
        );
        let next =
            ((i32::from(current) + delta_minutes).rem_euclid(i32::from(MINUTES_PER_DAY))) as u16;
        let state = &mut self.time_slots[slot.index()];
        state.invalid = false;
        state.last_synced = next;

        let formatted = format_time_of_day(next);
        state
            .input
            .update(cx, |input, cx| input.set_value(&formatted, cx));
        self.patch_quiet_hours(slot.patch_minute(next), cx);
    }

    fn patch_quiet_hours(&self, patch: MobilePushQuietHoursPatch, cx: &mut Context<Self>) {
        self.store.update(cx, |store, cx| {
            store.update_prefs(|p| p.notify_mobile_push_quiet_hours = Some(patch), cx);
        });
    }

    fn render_time_input_box(&self, slot: QuietTimeSlot, cx: &Context<Self>) -> impl IntoElement {
        div()
            .debug_selector(move || slot.debug_id().to_string())
            .w(px(76.0))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _window, cx| {
                let step = if event.keystroke.modifiers.shift {
                    15
                } else {
                    1
                };

                match event.keystroke.key.as_str() {
                    "up" => {
                        cx.stop_propagation();
                        this.step_time_slot(slot, step, cx);
                    }
                    "down" => {
                        cx.stop_propagation();
                        this.step_time_slot(slot, -step, cx);
                    }
                    _ => {}
                }
            }))
            .child(self.time_slots[slot.index()].input.clone())
    }

    #[cfg(test)]
    pub(crate) fn test_time_inputs(&self) -> (Entity<TextInputView>, Entity<TextInputView>) {
        (
            self.time_slots[QuietTimeSlot::Start.index()].input.clone(),
            self.time_slots[QuietTimeSlot::End.index()].input.clone(),
        )
    }

    #[cfg(test)]
    pub(crate) fn step_time_slot_for_test(
        &mut self,
        is_end: bool,
        delta_minutes: i32,
        cx: &mut Context<Self>,
    ) {
        let slot = if is_end {
            QuietTimeSlot::End
        } else {
            QuietTimeSlot::Start
        };

        self.step_time_slot(slot, delta_minutes, cx);
    }

    #[cfg(test)]
    pub(crate) fn has_invalid_time_input_for_test(&self) -> bool {
        self.time_slots.iter().any(|slot| slot.invalid)
    }
}

impl Render for NotificationsSettingsPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for slot in QuietTimeSlot::ALL {
            if self.time_slots[slot.index()].blur_sub.is_none() {
                let input_focus = self.time_slots[slot.index()]
                    .input
                    .read(cx)
                    .focus_handle(cx);
                self.time_slots[slot.index()].blur_sub =
                    Some(cx.on_blur(&input_focus, window, move |this, _window, cx| {
                        this.commit_time_input(slot, cx);
                    }));
            }
        }

        if self.pending_restore_focus {
            self.pending_restore_focus = false;
            window.focus(&self.focus_handle, cx);
        }

        let (fg_muted, danger) = {
            let theme = cx.theme();
            (theme.fg_muted, theme.danger)
        };

        let (notify_turn, notify_approval, notify_show_output, notify_mobile_push, quiet_hours) = {
            let prefs = self.store.read(cx).preferences();

            (
                prefs.notify_on_turn_complete,
                prefs.notify_on_approval,
                prefs.notify_show_output_preview,
                prefs.notify_mobile_push,
                prefs.notify_mobile_push_quiet_hours.normalized(),
            )
        };

        let bind = SettingsBinder::new(&self.store);

        let desktop_group = SettingGroup::new()
            .title(tr!(cx, "settings.notify_desktop_group"))
            .row(bind.toggle(
                "settings-notify-turn",
                tr!(cx, "settings.notify_turn_complete"),
                Some(tr!(cx, "settings.notify_turn_complete_desc")),
                notify_turn,
                None,
                |enabled| AppPreferencesPatch {
                    notify_on_turn_complete: Some(enabled),
                    ..AppPreferencesPatch::default()
                },
            ))
            .row(bind.toggle(
                "settings-notify-approval",
                tr!(cx, "settings.notify_approval"),
                Some(tr!(cx, "settings.notify_approval_desc")),
                notify_approval,
                None,
                |enabled| AppPreferencesPatch {
                    notify_on_approval: Some(enabled),
                    ..AppPreferencesPatch::default()
                },
            ))
            .row(bind.toggle(
                "settings-notify-show-output",
                tr!(cx, "settings.notify_show_output_preview"),
                Some(tr!(cx, "settings.notify_show_output_preview_desc")),
                notify_show_output,
                None,
                |enabled| AppPreferencesPatch {
                    notify_show_output_preview: Some(enabled),
                    ..AppPreferencesPatch::default()
                },
            ));

        let mobile_hint = match &self.remote_status {
            Some(status) if status.enabled => {
                let push_count = status
                    .paired_devices
                    .iter()
                    .filter(|d| d.push_enabled)
                    .count();

                if push_count == 0 {
                    tr!(cx, "settings.notify_mobile_push_status_none")
                } else {
                    tr!(
                        cx,
                        "settings.notify_mobile_push_status_active",
                        count = push_count
                    )
                }
            }
            _ => tr!(cx, "settings.notify_mobile_push_status_disabled"),
        };

        let store_mobile = self.store.clone();
        let is_quiet_now = notify_mobile_push && is_quiet_hours_active_now(quiet_hours);

        let mut mobile_group = SettingGroup::new()
            .title(tr!(cx, "settings.notify_mobile_group"))
            .row(
                SettingRow::new(tr!(cx, "settings.notify_mobile_push"))
                    .description(format!(
                        "{} {}",
                        tr!(cx, "settings.notify_mobile_push_desc"),
                        mobile_hint
                    ))
                    .control(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(
                                Button::new(
                                    "settings-notify-open-remote",
                                    tr!(cx, "settings.notify_mobile_push_configure"),
                                )
                                .size(UiSize::Xs)
                                .secondary()
                                .on_click(cx.listener(
                                    |_this, _event, _window, cx| {
                                        cx.emit(NotificationsPanelEvent::OpenRemoteSettings);
                                    },
                                )),
                            )
                            .child(
                                ToggleSwitch::new(
                                    "settings-notify-mobile-push",
                                    notify_mobile_push,
                                )
                                .on_toggle(
                                    move |&checked, _window, cx| {
                                        store_mobile.update(cx, |store, cx| {
                                            store.update_prefs(
                                                |p| p.notify_mobile_push = Some(checked),
                                                cx,
                                            );
                                        });
                                    },
                                ),
                            ),
                    ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.notify_mobile_push_quiet_hours"))
                    .description(tr!(
                        cx,
                        "settings.notify_mobile_push_quiet_hours_desc",
                        timezone = self.local_timezone.as_str()
                    ))
                    .control(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .when(is_quiet_now, |el| {
                                el.child(
                                    Badge::new(tr!(
                                        cx,
                                        "settings.notify_mobile_push_quiet_hours_active_badge"
                                    ))
                                    .tone(UiTone::Warn),
                                )
                            })
                            .child(
                                div()
                                    .debug_selector(|| "settings-notify-quiet-hours-toggle".into())
                                    .child(
                                        ToggleSwitch::new(
                                            "settings-notify-quiet-hours-toggle",
                                            quiet_hours.enabled,
                                        )
                                        .disabled(!notify_mobile_push)
                                        .on_toggle(
                                            cx.listener(|this, &checked, _window, cx| {
                                                this.patch_quiet_hours(
                                                    MobilePushQuietHoursPatch {
                                                        enabled: Some(checked),
                                                        ..MobilePushQuietHoursPatch::default()
                                                    },
                                                    cx,
                                                );
                                            }),
                                        ),
                                    ),
                            ),
                    ),
            );

        if notify_mobile_push && quiet_hours.enabled {
            let start_label = format_time_of_day(quiet_hours.start_minute);
            let end_label = format_time_of_day(quiet_hours.end_minute);
            let any_time_invalid = self.time_slots.iter().any(|slot| slot.invalid);

            let time_desc = if quiet_hours.has_same_start_and_end() {
                tr!(cx, "settings.notify_mobile_push_quiet_hours_time_equal")
            } else if quiet_hours.is_cross_midnight() {
                tr!(
                    cx,
                    "settings.notify_mobile_push_quiet_hours_time_overnight",
                    start = start_label.as_str(),
                    end = end_label.as_str()
                )
            } else {
                tr!(
                    cx,
                    "settings.notify_mobile_push_quiet_hours_time_same_day",
                    start = start_label.as_str(),
                    end = end_label.as_str()
                )
            };

            let time_control = div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(self.render_time_input_box(QuietTimeSlot::Start, cx))
                .child(div().text_size(px(12.5)).text_color(fg_muted).child("–"))
                .child(self.render_time_input_box(QuietTimeSlot::End, cx))
                .when(quiet_hours.is_cross_midnight(), |el| {
                    el.child(
                        Badge::new(tr!(cx, "settings.notify_mobile_push_quiet_hours_next_day"))
                            .tone(UiTone::Neutral),
                    )
                });

            mobile_group = mobile_group.row(
                SettingRow::new(tr!(cx, "settings.notify_mobile_push_quiet_hours_time"))
                    .description(time_desc)
                    .control(time_control),
            );

            if any_time_invalid {
                mobile_group = mobile_group.row(
                    div()
                        .w_full()
                        .min_w_0()
                        .px(px(16.0))
                        .py(px(8.0))
                        .text_size(px(12.0))
                        .text_color(danger)
                        .child(tr!(
                            cx,
                            "settings.notify_mobile_push_quiet_hours_time_invalid"
                        )),
                );
            }

            let days_desc = if !quiet_hours.has_any_weekday() {
                tr!(cx, "settings.notify_mobile_push_quiet_hours_days_empty")
            } else if quiet_hours.is_cross_midnight()
                && quiet_hours.weekdays != QUIET_HOURS_WEEKDAYS_ALL
            {
                tr!(
                    cx,
                    "settings.notify_mobile_push_quiet_hours_days_overnight_desc"
                )
            } else {
                tr!(cx, "settings.notify_mobile_push_quiet_hours_days_desc")
            };

            let presets = div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(
                    Button::new(
                        "settings-notify-quiet-preset-all",
                        tr!(
                            cx,
                            "settings.notify_mobile_push_quiet_hours_preset_every_day"
                        ),
                    )
                    .size(UiSize::Xs)
                    .selected(quiet_hours.weekdays == QUIET_HOURS_WEEKDAYS_ALL)
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.patch_quiet_hours(
                            MobilePushQuietHoursPatch {
                                weekdays: Some(QUIET_HOURS_WEEKDAYS_ALL),
                                ..MobilePushQuietHoursPatch::default()
                            },
                            cx,
                        );
                    })),
                )
                .child(
                    Button::new(
                        "settings-notify-quiet-preset-workdays",
                        tr!(
                            cx,
                            "settings.notify_mobile_push_quiet_hours_preset_workdays"
                        ),
                    )
                    .size(UiSize::Xs)
                    .selected(quiet_hours.weekdays == QUIET_HOURS_WEEKDAYS_WORKDAYS)
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.patch_quiet_hours(
                            MobilePushQuietHoursPatch {
                                weekdays: Some(QUIET_HOURS_WEEKDAYS_WORKDAYS),
                                ..MobilePushQuietHoursPatch::default()
                            },
                            cx,
                        );
                    })),
                )
                .child(
                    Button::new(
                        "settings-notify-quiet-preset-weekends",
                        tr!(
                            cx,
                            "settings.notify_mobile_push_quiet_hours_preset_weekends"
                        ),
                    )
                    .size(UiSize::Xs)
                    .selected(quiet_hours.weekdays == QUIET_HOURS_WEEKDAYS_WEEKENDS)
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.patch_quiet_hours(
                            MobilePushQuietHoursPatch {
                                weekdays: Some(QUIET_HOURS_WEEKDAYS_WEEKENDS),
                                ..MobilePushQuietHoursPatch::default()
                            },
                            cx,
                        );
                    })),
                );

            let mut weekday_pills = div().flex().flex_wrap().items_center().gap(px(6.0));

            for (day_idx, btn_id, label_key) in WEEKDAY_KEYS {
                let active = quiet_hours.has_weekday(day_idx);
                let label: SharedString = nmd_i18n::translate_in_app(cx, label_key);

                weekday_pills = weekday_pills.child(
                    Button::new(btn_id, label)
                        .size(UiSize::Xs)
                        .selected(active)
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            let current = this
                                .store
                                .read(cx)
                                .preferences()
                                .notify_mobile_push_quiet_hours;

                            this.patch_quiet_hours(
                                MobilePushQuietHoursPatch {
                                    weekdays: Some(current.toggled_weekdays(day_idx)),
                                    ..MobilePushQuietHoursPatch::default()
                                },
                                cx,
                            );
                        })),
                );
            }

            mobile_group = mobile_group.row(
                SettingRow::new(tr!(cx, "settings.notify_mobile_push_quiet_hours_days"))
                    .description(days_desc)
                    .stacked()
                    .header_action(presets)
                    .control(weekday_pills),
            );
        }

        div()
            .track_focus(&self.focus_handle)
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .gap(px(16.0))
            .child(desktop_group)
            .child(mobile_group)
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Focusable, TestAppContext};
    use nmd_protocol::remote::{
        MobilePushQuietHoursPatch, QUIET_HOURS_WEEKDAYS_ALL, QUIET_HOURS_WEEKDAYS_WEEKENDS,
        QUIET_HOURS_WEEKDAYS_WORKDAYS,
    };
    use tempfile::TempDir;

    use crate::app_runtime::AppRuntime;
    use crate::views::settings_dialog::SettingsSection;
    use crate::views::test_support::{init_test_app, mount_main_view, wait_for_runtime};

    #[gpui::test]
    async fn notifications_panel_edits_minute_precision_quiet_hours_and_weekdays(
        cx: &mut TestAppContext,
    ) {
        init_test_app(cx);
        let dir = TempDir::new().expect("temp dir");
        let runtime = AppRuntime::open_in_memory(dir.path()).expect("in-memory runtime");
        let (view, visual_cx) = mount_main_view(runtime.clone(), cx);
        wait_for_runtime(&runtime, visual_cx).await;

        let (store, overlays, dialog) = view.read_with(visual_cx, |v, _| {
            (
                v.store.clone(),
                v.overlays().clone(),
                v.settings_dialog().clone(),
            )
        });
        overlays.update(visual_cx, |o, cx| o.open_settings(cx));
        let panel = dialog.update(visual_cx, |d, cx| {
            d.set_section_for_test(SettingsSection::Notifications, cx);
            d.notifications_panel_for_test(cx)
        });

        store.update(visual_cx, |s, cx| {
            s.update_prefs(
                |p| {
                    p.notify_mobile_push_quiet_hours = Some(MobilePushQuietHoursPatch {
                        enabled: Some(true),
                        weekdays: Some(QUIET_HOURS_WEEKDAYS_WORKDAYS),
                        ..MobilePushQuietHoursPatch::default()
                    });
                },
                cx,
            );
        });

        let (start_input, end_input) = panel.read_with(visual_cx, |p, _| p.test_time_inputs());

        // Type exact-to-the-minute times including full-width colon via simulated keyboard input.
        start_input.update_in(visual_cx, |input, window, cx| {
            input.clear(window, cx);
            let handle = input.focus_handle(cx);
            window.focus(&handle, cx);
        });

        visual_cx.simulate_input("22:45");
        visual_cx.simulate_keystrokes("enter");
        visual_cx.run_until_parked();

        end_input.update_in(visual_cx, |input, window, cx| {
            input.clear(window, cx);
            let handle = input.focus_handle(cx);
            window.focus(&handle, cx);
        });

        visual_cx.simulate_input("7：15");
        visual_cx.simulate_keystrokes("enter");
        visual_cx.run_until_parked();

        let quiet = store.read_with(visual_cx, |s, _| {
            s.preferences().notify_mobile_push_quiet_hours
        });
        assert!(quiet.enabled);
        assert_eq!(quiet.start_minute, 22 * 60 + 45);
        assert_eq!(quiet.end_minute, 7 * 60 + 15);
        assert_eq!(quiet.weekdays, QUIET_HOURS_WEEKDAYS_WORKDAYS);
        assert_eq!(
            end_input.read_with(visual_cx, |i, _| i.text().to_string()),
            "07:15"
        );

        // Invalid input flags error state and reverts cleanly on Escape without closing Settings.
        start_input.update_in(visual_cx, |input, window, cx| {
            input.clear(window, cx);
            let handle = input.focus_handle(cx);
            window.focus(&handle, cx);
        });

        visual_cx.simulate_input("25:99");
        visual_cx.run_until_parked();
        assert!(panel.read_with(visual_cx, |p, _| p.has_invalid_time_input_for_test()));
        visual_cx.simulate_keystrokes("escape");
        visual_cx.run_until_parked();
        assert!(!panel.read_with(visual_cx, |p, _| p.has_invalid_time_input_for_test()));
        assert!(overlays.read_with(visual_cx, |o, _| o.is_settings_open()));
        assert_eq!(
            start_input.read_with(visual_cx, |i, _| i.text().to_string()),
            "22:45"
        );

        // Arrow stepping adjusts by exact minutes and wraps across midnight.
        panel.update(visual_cx, |p, cx| {
            p.step_time_slot_for_test(false, 15, cx);
            p.step_time_slot_for_test(true, -1, cx);
        });
        let quiet_stepped = store.read_with(visual_cx, |s, _| {
            s.preferences().notify_mobile_push_quiet_hours
        });
        assert_eq!(quiet_stepped.start_minute, 23 * 60);
        assert_eq!(quiet_stepped.end_minute, 7 * 60 + 14);

        // Weekday presets and toggles persist cleanly.
        store.update(visual_cx, |s, cx| {
            s.update_prefs(
                |p| {
                    p.notify_mobile_push_quiet_hours = Some(MobilePushQuietHoursPatch {
                        weekdays: Some(QUIET_HOURS_WEEKDAYS_WEEKENDS),
                        ..MobilePushQuietHoursPatch::default()
                    });
                },
                cx,
            );
        });

        assert_eq!(
            store
                .read_with(visual_cx, |s, _| s
                    .preferences()
                    .notify_mobile_push_quiet_hours)
                .weekdays,
            QUIET_HOURS_WEEKDAYS_WEEKENDS
        );

        store.update(visual_cx, |s, cx| {
            s.update_prefs(
                |p| {
                    p.notify_mobile_push_quiet_hours = Some(MobilePushQuietHoursPatch {
                        weekdays: Some(QUIET_HOURS_WEEKDAYS_ALL),
                        ..MobilePushQuietHoursPatch::default()
                    });
                },
                cx,
            );
        });

        assert_eq!(
            store
                .read_with(visual_cx, |s, _| s
                    .preferences()
                    .notify_mobile_push_quiet_hours)
                .weekdays,
            QUIET_HOURS_WEEKDAYS_ALL
        );
    }
}
