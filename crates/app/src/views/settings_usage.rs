//! Subscription quota settings panel mounted inside `SettingsDialog -> Agent -> Usage`.
//!
//! Only reacts to `(quota_revision, providers_revision)` and runs its 60-second reset countdown
//! timer while active, avoiding background work and redraws when hidden.

use gpui::{
    AnyElement, App, Context, Entity, FontWeight, InteractiveElement, IntoElement, ParentElement,
    Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Task, Window, div, px,
};
use nmd_base::id::ProviderId;
use nmd_chat::drivers::driver_for_kind;
use nmd_chat_ui::{ProviderIcon, format_exact_timestamp};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::quota::{
    ProviderQuotaSnapshot, ProviderQuotaSource, ProviderQuotaStatus,
    ProviderQuotaUnavailableReason, QuotaDisplayMode, QuotaExtraUsage, QuotaHealthTone,
    QuotaPaceStatus, compute_quota_pace, is_quota_supported_kind, quota_health_tone,
    remaining_quota_percent, used_quota_display_percent,
};
use nmd_storage::provider::ProviderConfig;
use nmd_ui::{
    ActiveTheme, Badge, Banner, Button, Card, Disableable, EmptyState, Icon, IconButton, IconName,
    SegmentOption, SegmentedControl, Spinner, Theme, UiSize, UiTone, tooltip_text,
};

use super::ShellOverlayState;
use super::quota_helpers::{
    build_quota_progress_bar, format_credits_balance, format_currency_amount, format_plan_label,
    format_quota_reset_duration, format_quota_window_label, group_quota_windows,
};
use crate::app_runtime::now_ms;
use crate::app_state::AppState;
use crate::utils::{resolve_provider_logo, schedule_relative_time_refresh};

const COUNTDOWN_TICK_MS: u64 = 60_000;

pub(crate) struct UsageSettingsPanel {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    active: bool,
    last_revisions: (u64, u64),
    countdown_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl UsageSettingsPanel {
    pub(crate) fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_revs = {
            let state = store.read(cx);

            (state.quota_revision(), state.providers_revision())
        };

        let store_sub = cx.observe(&store, |this, store, cx| {
            let state = store.read(cx);
            let revs = (state.quota_revision(), state.providers_revision());

            if revs == this.last_revisions {
                return;
            }

            this.last_revisions = revs;

            if this.active {
                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|this, cx| {
            if this.active {
                cx.notify();
            }
        });

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            if this.active {
                cx.notify();
            }
        });

        Self {
            store,
            overlays,
            active: false,
            last_revisions: initial_revs,
            countdown_task: None,
            _subscriptions: vec![store_sub, theme_sub, locale_sub],
        }
    }

    pub(crate) fn on_activated(&mut self, cx: &mut Context<Self>) {
        self.active = true;

        self.schedule_countdown_tick(cx);

        self.store.update(cx, |store, cx| {
            store.refresh_provider_quotas(None, false, cx);
        });

        cx.notify();
    }

    pub(crate) fn on_deactivated(&mut self) {
        self.active = false;
        self.countdown_task = None;
    }

    fn schedule_countdown_tick(&mut self, cx: &mut Context<Self>) {
        if !self.active {
            self.countdown_task = None;

            return;
        }

        self.countdown_task = Some(schedule_relative_time_refresh(
            COUNTDOWN_TICK_MS,
            cx,
            |this, cx| {
                if this.active {
                    this.schedule_countdown_tick(cx);

                    cx.notify();
                } else {
                    this.countdown_task = None;
                }
            },
        ));
    }

    fn open_providers_section(&self, provider_id: Option<ProviderId>, cx: &mut Context<Self>) {
        let target_id = provider_id.or_else(|| {
            self.store
                .read(cx)
                .providers()
                .first()
                .map(|p| p.id.clone())
        });

        if let Some(pid) = target_id {
            self.overlays.update(cx, |overlays, cx| {
                overlays.open_provider_settings(pid, cx);
            });
        }
    }

    fn render_provider_card(
        &self,
        provider: &ProviderConfig,
        snapshot: Option<&ProviderQuotaSnapshot>,
        is_refreshing: bool,
        display_mode: QuotaDisplayMode,
        current_ms: u64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let logo = resolve_provider_logo(Some(provider.kind()), Some(&provider.icon));
        let driver_name = driver_for_kind(provider.kind()).metadata().display_name;
        let has_data = snapshot.is_some_and(ProviderQuotaSnapshot::has_display_data);
        let plan_label = snapshot.and_then(|s| format_plan_label(s.plan_type.as_deref()));

        let is_fetching =
            is_refreshing || snapshot.is_some_and(|s| s.status == ProviderQuotaStatus::Fetching);

        let source_label = snapshot.and_then(|s| s.source).map(|src| match src {
            ProviderQuotaSource::Live => tr!(cx, "quota.source_live"),
            ProviderQuotaSource::Sdk => tr!(cx, "quota.source_sdk"),
            ProviderQuotaSource::Rpc => tr!(cx, "quota.source_rpc"),
            ProviderQuotaSource::Cli => tr!(cx, "quota.source_cli"),
        });

        let mut title_line = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .text_size(px(13.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_primary)
                    .child(provider.name.clone()),
            )
            .child(Badge::new(driver_name).tone(UiTone::Neutral).compact());

        if let Some(plan) = plan_label {
            title_line = title_line.child(Badge::new(plan).tone(UiTone::Accent).compact());
        }

        let mut identity_col = div().flex().flex_col().min_w_0().child(title_line);

        if let Some(email) = snapshot.and_then(|s| s.email.as_deref()) {
            identity_col = identity_col.child(
                div()
                    .mt(px(2.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(SharedString::from(email.to_string())),
            );
        }

        let mut right_actions = div().flex().items_center().gap(px(8.0)).flex_shrink_0();

        if let Some(label) = source_label
            && has_data
        {
            let mut badge = Badge::new(label).tone(UiTone::Neutral).compact();

            if snapshot.and_then(|s| s.source) == Some(ProviderQuotaSource::Live) {
                badge = badge.leading(Icon::new(IconName::Radio).size(px(10.0)).color(theme.ok));
            }

            right_actions = right_actions.child(badge);
        }

        let provider_id_for_refresh = provider.id.clone();
        let store_for_refresh = self.store.clone();

        let refresh_btn = IconButton::new(
            SharedString::from(format!("usage-refresh-provider-{}", provider.id.as_str())),
            IconName::RefreshCw,
        )
        .size(UiSize::Sm)
        .outline()
        .disabled(is_fetching || !provider.enabled)
        .tooltip(tooltip_text(tr!(cx, "quota.refresh_provider")))
        .on_click(move |_event, _window, cx| {
            store_for_refresh.update(cx, |store, cx| {
                store.refresh_provider_quotas(Some(provider_id_for_refresh.clone()), true, cx);
            });
        });

        right_actions = right_actions.child(refresh_btn);

        let header = div()
            .flex()
            .items_start()
            .justify_between()
            .gap(px(12.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(32.0))
                            .flex_shrink_0()
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(theme.border_subtle)
                            .bg(theme.bg_panel)
                            .child(
                                ProviderIcon::new(logo)
                                    .size(px(16.0))
                                    .color(theme.fg_primary)
                                    .accent_css(provider.accent_color.as_deref()),
                            ),
                    )
                    .child(identity_col),
            )
            .child(right_actions);

        let mut card = Card::new().hairline().padding(16.0).child(header);

        if let Some(snap) = snapshot
            && snap.status == ProviderQuotaStatus::Error
            && has_data
            && let Some(err) = snap.error.as_deref()
        {
            card = card.child(
                div().mt(px(12.0)).child(
                    Banner::new(
                        UiTone::Warn,
                        tr!(cx, "quota.status_retained_error", error = err),
                    )
                    .icon(IconName::TriangleAlert)
                    .compact(),
                ),
            );
        }

        let body: AnyElement = if let Some(snap) = snapshot
            && has_data
        {
            self.render_quota_data_body(snap, display_mode, current_ms, cx)
        } else if is_fetching {
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .py(px(6.0))
                .child(Spinner::new().size(px(14.0)).color(theme.fg_muted))
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "quota.status_checking")),
                )
                .into_any_element()
        } else if let Some(snap) = snapshot
            && snap.status == ProviderQuotaStatus::Error
        {
            let pid_retry = provider.id.clone();
            let store_retry = self.store.clone();

            let mut msg_col = div().flex().flex_col().min_w_0().child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_primary)
                    .child(tr!(cx, "quota.status_error_title")),
            );

            if let Some(err) = snap.error.as_deref() {
                msg_col = msg_col.child(
                    div()
                        .mt(px(2.0))
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(SharedString::from(err.to_string())),
                );
            }

            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(theme.danger.opacity(0.28))
                .bg(theme.danger.opacity(0.08))
                .px(px(12.0))
                .py(px(10.0))
                .child(
                    div()
                        .flex()
                        .items_start()
                        .gap(px(8.0))
                        .min_w_0()
                        .child(
                            Icon::new(IconName::CircleAlert)
                                .size(px(15.0))
                                .color(theme.danger),
                        )
                        .child(msg_col),
                )
                .child(
                    Button::new(
                        SharedString::from(format!("usage-error-retry-{}", provider.id.as_str())),
                        tr!(cx, "quota.retry"),
                    )
                    .outline()
                    .size(UiSize::Sm)
                    .icon(IconName::RefreshCw)
                    .on_click(move |_event, _window, cx| {
                        store_retry.update(cx, |store, cx| {
                            store.refresh_provider_quotas(Some(pid_retry.clone()), true, cx);
                        });
                    }),
                )
                .into_any_element()
        } else if let Some(snap) = snapshot
            && snap.status == ProviderQuotaStatus::Unavailable
        {
            self.render_unavailable_box(provider, snap.unavailable_reason, cx)
        } else {
            let pid_check = provider.id.clone();
            let store_check = self.store.clone();

            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .py(px(4.0))
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "quota.status_not_checked")),
                )
                .child(
                    Button::new(
                        SharedString::from(format!("usage-check-now-{}", provider.id.as_str())),
                        tr!(cx, "quota.refresh_all"),
                    )
                    .outline()
                    .size(UiSize::Sm)
                    .icon(IconName::RefreshCw)
                    .on_click(move |_event, _window, cx| {
                        store_check.update(cx, |store, cx| {
                            store.refresh_provider_quotas(Some(pid_check.clone()), true, cx);
                        });
                    }),
                )
                .into_any_element()
        };

        card.child(div().mt(px(14.0)).child(body))
            .into_any_element()
    }

    fn render_quota_data_body(
        &self,
        snapshot: &ProviderQuotaSnapshot,
        display_mode: QuotaDisplayMode,
        current_ms: u64,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();

        let mut container = div().flex().flex_col().gap(px(14.0));

        for group in group_quota_windows(&snapshot.windows) {
            let mut rows = div().flex().flex_col().gap(px(12.0));

            for window in group.windows {
                let left_pct = remaining_quota_percent(window.used_percent);
                let used_pct = used_quota_display_percent(window.used_percent);
                let tone = quota_health_tone(window.used_percent);
                let pace = compute_quota_pace(window, current_ms);

                let reset_duration =
                    format_quota_reset_duration(window.resets_at_ms, current_ms, cx);

                let exact_reset = window
                    .resets_at_ms
                    .and_then(|ms| format_exact_timestamp(ms, current_ms));

                let value_text = match display_mode {
                    QuotaDisplayMode::Remaining => {
                        tr!(cx, "quota.remaining_percent", pct = left_pct)
                    }
                    QuotaDisplayMode::Used => tr!(cx, "quota.used_percent", pct = used_pct),
                };

                let value_color = match tone {
                    QuotaHealthTone::Danger => theme.danger,
                    QuotaHealthTone::Warn => theme.warn,
                    QuotaHealthTone::Ok => theme.fg_primary,
                };

                let mut left_label = div().flex().items_center().gap(px(8.0)).min_w_0().child(
                    div()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_primary)
                        .child(format_quota_window_label(window, cx)),
                );

                if let Some(pace_info) = pace {
                    let (pace_label, pace_color) = match pace_info.status {
                        QuotaPaceStatus::Ahead => (tr!(cx, "quota.pace_ahead"), theme.warn),
                        QuotaPaceStatus::Under => (tr!(cx, "quota.pace_under"), theme.ok),
                        QuotaPaceStatus::On => (tr!(cx, "quota.pace_on"), theme.fg_muted),
                    };

                    let tip = tr!(
                        cx,
                        "quota.pace_tooltip",
                        elapsed = pace_info.elapsed_percent,
                        remaining = pace_info.remaining_time_percent
                    );

                    left_label = left_label.child(
                        div()
                            .id(SharedString::from(format!(
                                "quota-pace-{}-{}",
                                snapshot.provider_id.as_str(),
                                window.id
                            )))
                            .flex_shrink_0()
                            .text_size(px(11.0))
                            .text_color(pace_color)
                            .tooltip(tooltip_text(tip))
                            .child(pace_label),
                    );
                }

                let mut win_col = div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .justify_between()
                            .gap(px(8.0))
                            .child(left_label)
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(value_color)
                                    .child(value_text),
                            ),
                    )
                    .child(build_quota_progress_bar(
                        window.used_percent,
                        display_mode,
                        pace,
                        false,
                    ));

                if reset_duration.is_some() || exact_reset.is_some() {
                    let mut reset_row = div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(reset_duration.unwrap_or_default());

                    if let Some(exact) = exact_reset {
                        reset_row = reset_row.child(tr!(
                            cx,
                            "quota.resets_at_exact",
                            time = exact.as_ref()
                        ));
                    }

                    win_col = win_col.child(reset_row);
                }

                rows = rows.child(win_col);
            }

            if let Some(title) = group.title {
                let mut group_header = div().flex().flex_col().gap(px(2.0)).child(
                    div()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.fg_primary)
                        .child(SharedString::from(title.to_string())),
                );

                if let Some(desc) = group.description {
                    group_header = group_header.child(
                        div()
                            .text_size(px(11.0))
                            .text_color(theme.fg_muted)
                            .child(SharedString::from(desc.to_string())),
                    );
                }

                container = container.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_panel)
                        .p(px(12.0))
                        .child(group_header)
                        .child(rows),
                );
            } else {
                container = container.child(rows);
            }
        }

        if let Some(extra) = snapshot.extra_usage.as_ref() {
            let enabled = extra.is_enabled();

            let status_badge = Badge::new(if enabled {
                tr!(cx, "quota.extra_usage_enabled")
            } else {
                tr!(cx, "quota.extra_usage_disabled")
            })
            .tone(if enabled { UiTone::Ok } else { UiTone::Neutral })
            .compact();

            let detail_text: Option<SharedString> = if enabled {
                match extra {
                    QuotaExtraUsage::Credits {
                        balance, unlimited, ..
                    } => {
                        if *unlimited {
                            Some(tr!(cx, "quota.extra_credits_unlimited"))
                        } else {
                            balance.map(|val| {
                                let formatted = format_credits_balance(val);

                                tr!(
                                    cx,
                                    "quota.extra_credits_balance",
                                    amount = formatted.as_str()
                                )
                            })
                        }
                    }
                    QuotaExtraUsage::Currency {
                        currency_code,
                        spent,
                        limit,
                        spent_percent,
                        ..
                    } => match (spent, limit) {
                        (Some(s), Some(l)) => {
                            let s_str = format_currency_amount(*s, currency_code);
                            let l_str = format_currency_amount(*l, currency_code);

                            Some(tr!(
                                cx,
                                "quota.extra_usage_spend",
                                spent = s_str.as_str(),
                                limit = l_str.as_str()
                            ))
                        }
                        (Some(s), None) => {
                            let s_str = format_currency_amount(*s, currency_code);

                            Some(tr!(
                                cx,
                                "quota.extra_usage_spent_only",
                                spent = s_str.as_str()
                            ))
                        }
                        (None, _) => spent_percent.map(|pct| {
                            let rounded = pct.round().clamp(0.0, 100.0) as u8;

                            tr!(cx, "quota.used_percent", pct = rounded)
                        }),
                    },
                }
            } else {
                None
            };

            let mut top_row = div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.fg_primary)
                                .child(tr!(cx, "quota.extra_usage")),
                        )
                        .child(status_badge),
                );

            if let Some(detail) = detail_text {
                top_row = top_row.child(
                    div()
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_primary)
                        .child(detail),
                );
            }

            let mut extra_section = div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .pt(px(12.0))
                .border_t_1()
                .border_color(theme.border_subtle)
                .child(top_row);

            if let QuotaExtraUsage::Currency {
                enabled: true,
                spent_percent: Some(pct),
                ..
            } = extra
            {
                extra_section = extra_section.child(build_quota_progress_bar(
                    *pct,
                    QuotaDisplayMode::Used,
                    None,
                    true,
                ));
            }

            container = container.child(extra_section);
        }

        container.into_any_element()
    }

    fn render_unavailable_box(
        &self,
        provider: &ProviderConfig,
        reason: Option<ProviderQuotaUnavailableReason>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();

        let (title, desc, icon, opens_providers) =
            match reason.unwrap_or(ProviderQuotaUnavailableReason::ProbeFailed) {
                ProviderQuotaUnavailableReason::NotSignedIn => (
                    tr!(cx, "quota.unavailable_not_signed_in_title"),
                    tr!(cx, "quota.unavailable_not_signed_in_desc"),
                    IconName::UserX,
                    false,
                ),
                ProviderQuotaUnavailableReason::ApiKey => (
                    tr!(cx, "quota.unavailable_api_key_title"),
                    tr!(cx, "quota.unavailable_api_key_desc"),
                    IconName::KeyRound,
                    true,
                ),
                ProviderQuotaUnavailableReason::NotInstalled => (
                    tr!(cx, "quota.unavailable_not_installed_title"),
                    tr!(cx, "quota.unavailable_not_installed_desc"),
                    IconName::Terminal,
                    true,
                ),
                ProviderQuotaUnavailableReason::Disabled => (
                    tr!(cx, "quota.unavailable_disabled_title"),
                    tr!(cx, "quota.unavailable_disabled_desc"),
                    IconName::PowerOff,
                    true,
                ),
                ProviderQuotaUnavailableReason::Unsupported => (
                    tr!(cx, "quota.unavailable_unsupported_title"),
                    tr!(cx, "quota.unavailable_unsupported_desc"),
                    IconName::CircleAlert,
                    true,
                ),
                ProviderQuotaUnavailableReason::ProbeFailed => (
                    tr!(cx, "quota.unavailable_probe_failed_title"),
                    tr!(cx, "quota.unavailable_probe_failed_desc"),
                    IconName::CircleAlert,
                    false,
                ),
            };

        let action_btn = if opens_providers {
            let pid = provider.id.clone();

            Button::new(
                SharedString::from(format!("usage-open-providers-{}", provider.id.as_str())),
                tr!(cx, "quota.open_providers"),
            )
            .outline()
            .size(UiSize::Sm)
            .trailing_icon(IconName::ExternalLink)
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.open_providers_section(Some(pid.clone()), cx);
            }))
        } else {
            let pid = provider.id.clone();
            let store = self.store.clone();

            Button::new(
                SharedString::from(format!("usage-retry-{}", provider.id.as_str())),
                tr!(cx, "quota.retry"),
            )
            .outline()
            .size(UiSize::Sm)
            .icon(IconName::RefreshCw)
            .on_click(move |_event, _window, cx| {
                store.update(cx, |store, cx| {
                    store.refresh_provider_quotas(Some(pid.clone()), true, cx);
                });
            })
        };

        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_panel)
            .px(px(12.0))
            .py(px(10.0))
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(10.0))
                    .min_w_0()
                    .child(Icon::new(icon).size(px(15.0)).color(theme.fg_muted))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.fg_primary)
                                    .child(title),
                            )
                            .child(
                                div()
                                    .mt(px(2.0))
                                    .text_size(px(11.0))
                                    .text_color(theme.fg_muted)
                                    .child(desc),
                            ),
                    ),
            )
            .child(action_btn)
            .into_any_element()
    }
}

impl Render for UsageSettingsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let current_ms = now_ms();

        let (supported_providers, quotas_map, refreshing_all, display_mode) = {
            let state = self.store.read(cx);

            let supported: Vec<ProviderConfig> = state
                .providers()
                .iter()
                .filter(|p| is_quota_supported_kind(p.kind()))
                .cloned()
                .collect();

            (
                supported,
                state.provider_quotas().clone(),
                state.is_refreshing_all_quotas(),
                state.quota_display_mode(),
            )
        };

        let signed_in_count = supported_providers
            .iter()
            .filter(|p| {
                p.enabled
                    && quotas_map
                        .get(&p.id)
                        .is_some_and(ProviderQuotaSnapshot::has_display_data)
            })
            .count();

        let latest_checked_ms = supported_providers
            .iter()
            .filter_map(|p| quotas_map.get(&p.id).map(|s| s.checked_at_ms))
            .max()
            .unwrap_or(0);

        let last_updated_text = format_exact_timestamp(latest_checked_ms, current_ms)
            .map(|formatted| tr!(cx, "quota.last_updated", time = formatted.as_ref()))
            .unwrap_or_else(|| tr!(cx, "quota.not_checked_yet"));

        let selected_mode_idx = match display_mode {
            QuotaDisplayMode::Remaining => 0,
            QuotaDisplayMode::Used => 1,
        };

        let store_for_mode = self.store.clone();

        let mode_control = SegmentedControl::new(
            "usage-display-mode",
            vec![
                SegmentOption::text(tr!(cx, "quota.mode_remaining")),
                SegmentOption::text(tr!(cx, "quota.mode_used")),
            ],
            selected_mode_idx,
        )
        .compact(true)
        .on_select(move |&idx, _window, cx| {
            let next = if idx == 1 {
                QuotaDisplayMode::Used
            } else {
                QuotaDisplayMode::Remaining
            };

            store_for_mode.update(cx, |store, cx| {
                store.set_quota_display_mode(next, cx);
            });
        });

        let store_for_refresh_all = self.store.clone();

        let refresh_all_btn = Button::new(
            "usage-refresh-all",
            if refreshing_all {
                tr!(cx, "quota.refreshing")
            } else {
                tr!(cx, "quota.refresh_all")
            },
        )
        .outline()
        .size(UiSize::Sm)
        .icon(IconName::RefreshCw)
        .disabled(refreshing_all || supported_providers.is_empty())
        .on_click(move |_event, _window, cx| {
            store_for_refresh_all.update(cx, |store, cx| {
                store.refresh_provider_quotas(None, true, cx);
            });
        });

        let toolbar = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(px(11.5))
                    .text_color(theme.fg_muted)
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .child(tr!(
                                cx,
                                "quota.signed_in_summary",
                                signed_in = signed_in_count,
                                total = supported_providers.len()
                            )),
                    )
                    .child("·")
                    .child(last_updated_text),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(mode_control)
                    .child(refresh_all_btn),
            );

        let mut root = div()
            .id("settings-usage-section")
            .debug_selector(|| "settings-usage-section".to_string())
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(toolbar);

        if supported_providers.is_empty() {
            root = root.child(
                Card::new().hairline().padding(16.0).child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(12.0))
                        .child(
                            EmptyState::new(IconName::Gauge, tr!(cx, "quota.empty_title"))
                                .description(tr!(cx, "quota.empty_desc")),
                        )
                        .child(
                            Button::new(
                                "usage-empty-open-providers",
                                tr!(cx, "quota.open_providers"),
                            )
                            .primary()
                            .size(UiSize::Sm)
                            .trailing_icon(IconName::ExternalLink)
                            .on_click(cx.listener(
                                |this, _event, _window, cx| {
                                    this.open_providers_section(None, cx);
                                },
                            )),
                        ),
                ),
            );
        } else {
            let mut list = div().flex().flex_col().gap(px(12.0));

            for provider in &supported_providers {
                let snapshot = quotas_map.get(&provider.id);

                let is_refreshing = self
                    .store
                    .read(cx)
                    .is_provider_quota_refreshing(&provider.id);

                list = list.child(self.render_provider_card(
                    provider,
                    snapshot,
                    is_refreshing,
                    display_mode,
                    current_ms,
                    cx,
                ));
            }

            root = root.child(list);
        }

        root
    }
}
