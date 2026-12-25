//! Subscription quota settings panel mounted inside `SettingsDialog -> Agent -> Usage`.
//!
//! Only reacts to `(quota_revision, providers_revision)` and runs its 60-second reset countdown
//! timer while active, avoiding background work and redraws when hidden.

use std::rc::Rc;

use gpui::{
    AnyElement, App, Context, Entity, FontWeight, InteractiveElement, IntoElement, ParentElement,
    Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Task, Window, div, px,
};
use nmd_base::id::ProviderId;
use nmd_chat::drivers::driver_for_kind;
use nmd_chat::quota::is_subscription_quota_provider;
use nmd_chat_ui::{ProviderIcon, ProviderLogo, format_exact_timestamp};
use nmd_i18n::{ActiveLocale, ResolvedLocale, tr};
use nmd_protocol::quota::{
    ProviderQuotaSnapshot, ProviderQuotaSource, ProviderQuotaStatus,
    ProviderQuotaUnavailableReason, QuotaDisplayMode, QuotaExtraUsage, QuotaHealthTone,
    QuotaPaceStatus, QuotaWindow, compute_quota_pace, quota_health_tone, remaining_quota_percent,
    used_quota_display_percent,
};
use nmd_ui::{
    ActiveTheme, Badge, Banner, Button, Card, Disableable, EmptyState, Icon, IconButton, IconName,
    Memoized, SegmentOption, SegmentedControl, Spinner, UiSize, UiTone, tooltip_text,
};

use super::ShellOverlayState;
use super::quota_helpers::{
    build_quota_progress_bar, format_credits_balance, format_currency_amount, format_plan_label,
    format_quota_reset_duration, format_quota_window_label, group_quota_windows,
};
use super::settings_helpers::observe_active_theme_locale;
use crate::app_runtime::now_ms;
use crate::app_state::AppState;
use crate::utils::{resolve_provider_logo, schedule_relative_time_refresh};

const COUNTDOWN_TICK_MS: u64 = 60_000;

struct CachedUsageWindow {
    window: QuotaWindow,
    label: SharedString,
    value_text: SharedString,
    tone: QuotaHealthTone,
    pace_id: SharedString,
}

struct CachedUsageWindowGroup {
    title: Option<SharedString>,
    description: Option<SharedString>,
    windows: Vec<CachedUsageWindow>,
}

struct CachedUsageExtra {
    enabled: bool,
    detail_text: Option<SharedString>,
    spent_percent: Option<f64>,
}

struct CachedUsageProviderCard {
    provider_id: ProviderId,
    provider_name: SharedString,
    accent_color: Option<String>,
    enabled: bool,
    logo: Option<ProviderLogo>,
    driver_name: &'static str,
    plan_label: Option<SharedString>,
    email: Option<SharedString>,
    source: Option<ProviderQuotaSource>,
    source_label: Option<SharedString>,
    has_data: bool,
    is_fetching: bool,
    status: Option<ProviderQuotaStatus>,
    error: Option<SharedString>,
    unavailable_reason: Option<ProviderQuotaUnavailableReason>,
    window_groups: Vec<CachedUsageWindowGroup>,
    extra_usage: Option<CachedUsageExtra>,
}

struct UsageViewCache {
    refreshing_all: bool,
    display_mode: QuotaDisplayMode,
    signed_in_count: usize,
    latest_checked_ms: u64,
    has_enabled_supported: bool,
    cards: Vec<CachedUsageProviderCard>,
}

pub(crate) struct UsageSettingsPanel {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    active: bool,
    last_revisions: (u64, u64),
    view_cache: Memoized<(u64, u64, ResolvedLocale), Rc<UsageViewCache>>,
    countdown_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl UsageSettingsPanel {
    pub(crate) fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let quota_store = store.read(cx).quota_store().clone();

        let initial_revs = {
            let quota = quota_store.read(cx);
            (quota.revision(), quota.providers_revision())
        };

        let store_sub = cx.observe(&quota_store, |this, quota_store, cx| {
            let quota = quota_store.read(cx);
            let revs = (quota.revision(), quota.providers_revision());

            if revs == this.last_revisions {
                return;
            }

            this.last_revisions = revs;

            if this.active {
                cx.notify();
            }
        });

        let [theme_sub, locale_sub] = observe_active_theme_locale(cx, |this| this.active);

        Self {
            store,
            overlays,
            active: false,
            last_revisions: initial_revs,
            view_cache: Memoized::new(),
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

    fn ensure_view_cache(&mut self, cx: &App) -> Rc<UsageViewCache> {
        let locale = cx.ui_locale();
        let state = self.store.read(cx);
        let quota = state.quota_store().read(cx);
        let key = (quota.revision(), quota.providers_revision(), locale);

        Rc::clone(self.view_cache.get_or_insert_with(key, || {
            let quotas_map = quota.quotas();
            let refreshing_all = quota.is_refreshing_all(state.providers());
            let display_mode = quota.display_mode();
            let mut signed_in_count = 0usize;
            let mut latest_checked_ms = 0u64;
            let mut has_enabled_supported = false;
            let mut cards = Vec::new();

            for provider in state
                .providers()
                .iter()
                .filter(|p| is_subscription_quota_provider(p))
            {
                if provider.enabled {
                    has_enabled_supported = true;
                }

                let snapshot = quotas_map.get(&provider.id);
                let has_data = snapshot.is_some_and(ProviderQuotaSnapshot::has_display_data);

                if provider.enabled && has_data {
                    signed_in_count += 1;
                }
                if let Some(snap) = snapshot {
                    latest_checked_ms = latest_checked_ms.max(snap.checked_at_ms);
                }

                let logo = resolve_provider_logo(Some(provider.ty()), Some(&provider.icon));
                let driver_name = driver_for_kind(provider.ty()).metadata().display_name;
                let plan_label = snapshot.and_then(|s| format_plan_label(s.plan_type.as_deref()));
                let is_fetching =
                    snapshot.is_some_and(|s| s.status == ProviderQuotaStatus::Fetching);
                let source = snapshot.and_then(|s| s.source);

                let source_label = source.map(|src| match src {
                    ProviderQuotaSource::Live => tr!(cx, "quota.source_live"),
                    ProviderQuotaSource::Sdk => tr!(cx, "quota.source_sdk"),
                    ProviderQuotaSource::Rpc => tr!(cx, "quota.source_rpc"),
                    ProviderQuotaSource::Cli => tr!(cx, "quota.source_cli"),
                });

                let window_groups = if let Some(snap) = snapshot
                    && has_data
                {
                    group_quota_windows(&snap.windows)
                        .into_iter()
                        .map(|group| CachedUsageWindowGroup {
                            title: group.title.map(|t| SharedString::from(t.to_string())),
                            description: group
                                .description
                                .map(|d| SharedString::from(d.to_string())),
                            windows: group
                                .windows
                                .into_iter()
                                .map(|window| {
                                    let left_pct = remaining_quota_percent(window.used_percent);
                                    let used_pct = used_quota_display_percent(window.used_percent);

                                    let value_text = match display_mode {
                                        QuotaDisplayMode::Remaining => {
                                            tr!(cx, "quota.remaining_percent", pct = left_pct)
                                        }
                                        QuotaDisplayMode::Used => {
                                            tr!(cx, "quota.used_percent", pct = used_pct)
                                        }
                                    };

                                    CachedUsageWindow {
                                        label: format_quota_window_label(window, cx),
                                        value_text,
                                        tone: quota_health_tone(window.used_percent),
                                        pace_id: SharedString::from(format!(
                                            "quota-pace-{}-{}",
                                            snap.provider_id.as_str(),
                                            window.id
                                        )),
                                        window: window.clone(),
                                    }
                                })
                                .collect(),
                        })
                        .collect()
                } else {
                    Vec::new()
                };

                let extra_usage = snapshot
                    .filter(|_| has_data)
                    .and_then(|snap| snap.extra_usage.as_ref())
                    .map(|extra| {
                        let enabled = extra.is_enabled();

                        let detail_text = if enabled {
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

                        let spent_percent = match extra {
                            QuotaExtraUsage::Currency {
                                enabled: true,
                                spent_percent,
                                ..
                            } => *spent_percent,
                            _ => None,
                        };

                        CachedUsageExtra {
                            enabled,
                            detail_text,
                            spent_percent,
                        }
                    });

                cards.push(CachedUsageProviderCard {
                    provider_id: provider.id.clone(),
                    provider_name: SharedString::from(provider.name.clone()),
                    accent_color: provider.accent_color.clone(),
                    enabled: provider.enabled,
                    logo,
                    driver_name,
                    plan_label,
                    email: snapshot
                        .and_then(|s| s.email.as_deref())
                        .map(|e| SharedString::from(e.to_string())),
                    source,
                    source_label,
                    has_data,
                    is_fetching,
                    status: snapshot.map(|s| s.status),
                    error: snapshot
                        .and_then(|s| s.error.as_deref())
                        .map(|e| SharedString::from(e.to_string())),
                    unavailable_reason: snapshot.and_then(|s| s.unavailable_reason),
                    window_groups,
                    extra_usage,
                });
            }

            Rc::new(UsageViewCache {
                refreshing_all,
                display_mode,
                signed_in_count,
                latest_checked_ms,
                has_enabled_supported,
                cards,
            })
        }))
    }

    fn render_provider_card(
        &self,
        card_data: &CachedUsageProviderCard,
        display_mode: QuotaDisplayMode,
        current_ms: u64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();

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
                    .child(card_data.provider_name.clone()),
            )
            .child(
                Badge::new(card_data.driver_name)
                    .tone(UiTone::Neutral)
                    .compact(),
            );

        if let Some(plan) = card_data.plan_label.clone() {
            title_line = title_line.child(Badge::new(plan).tone(UiTone::Accent).compact());
        }

        let mut identity_col = div().flex().flex_col().min_w_0().child(title_line);

        if let Some(email) = card_data.email.clone() {
            identity_col = identity_col.child(
                div()
                    .mt(px(2.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(email),
            );
        }

        let mut right_actions = div().flex().items_center().gap(px(8.0)).flex_shrink_0();

        if let Some(label) = card_data.source_label.clone()
            && card_data.has_data
        {
            let mut badge = Badge::new(label).tone(UiTone::Neutral).compact();
            if card_data.source == Some(ProviderQuotaSource::Live) {
                badge = badge.leading(Icon::new(IconName::Radio).size(px(10.0)).color(theme.ok));
            }
            right_actions = right_actions.child(badge);
        }

        let provider_id_for_refresh = card_data.provider_id.clone();
        let store_for_refresh = self.store.clone();

        let refresh_btn = IconButton::new(
            SharedString::from(format!(
                "usage-refresh-provider-{}",
                card_data.provider_id.as_str()
            )),
            IconName::RefreshCw,
        )
        .size(UiSize::Sm)
        .outline()
        .disabled(card_data.is_fetching || !card_data.enabled)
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
                                ProviderIcon::new(card_data.logo)
                                    .size(px(16.0))
                                    .color(theme.fg_primary)
                                    .accent_css(card_data.accent_color.as_deref()),
                            ),
                    )
                    .child(identity_col),
            )
            .child(right_actions);
        let mut card = Card::new().hairline().padding(16.0).child(header);

        if card_data.status == Some(ProviderQuotaStatus::Error)
            && card_data.has_data
            && let Some(err) = card_data.error.as_deref()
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

        let body: AnyElement = if card_data.has_data {
            self.render_quota_data_body(card_data, display_mode, current_ms, cx)
        } else if card_data.is_fetching {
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
        } else if card_data.status == Some(ProviderQuotaStatus::Error) {
            let pid_retry = card_data.provider_id.clone();
            let store_retry = self.store.clone();

            let mut msg_col = div().flex().flex_col().min_w_0().child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_primary)
                    .child(tr!(cx, "quota.status_error_title")),
            );

            if let Some(err) = card_data.error.clone() {
                msg_col = msg_col.child(
                    div()
                        .mt(px(2.0))
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(err),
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
                        SharedString::from(format!(
                            "usage-error-retry-{}",
                            card_data.provider_id.as_str()
                        )),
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
        } else if card_data.status == Some(ProviderQuotaStatus::Unavailable) {
            self.render_unavailable_box(&card_data.provider_id, card_data.unavailable_reason, cx)
        } else {
            let pid_check = card_data.provider_id.clone();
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
                        SharedString::from(format!(
                            "usage-check-now-{}",
                            card_data.provider_id.as_str()
                        )),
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
        card_data: &CachedUsageProviderCard,
        display_mode: QuotaDisplayMode,
        current_ms: u64,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let mut container = div().flex().flex_col().gap(px(14.0));

        for group in &card_data.window_groups {
            let mut rows = div().flex().flex_col().gap(px(12.0));

            for cached_win in &group.windows {
                let window = &cached_win.window;
                let pace = compute_quota_pace(window, current_ms);
                let reset_duration =
                    format_quota_reset_duration(window.resets_at_ms, current_ms, cx);
                let exact_reset = window
                    .resets_at_ms
                    .and_then(|ms| format_exact_timestamp(ms, current_ms));

                let value_color = match cached_win.tone {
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
                        .child(cached_win.label.clone()),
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
                            .id(cached_win.pace_id.clone())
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
                                    .child(cached_win.value_text.clone()),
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

            if let Some(title) = group.title.clone() {
                let mut group_header = div().flex().flex_col().gap(px(2.0)).child(
                    div()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.fg_primary)
                        .child(title),
                );

                if let Some(desc) = group.description.clone() {
                    group_header = group_header.child(
                        div()
                            .text_size(px(11.0))
                            .text_color(theme.fg_muted)
                            .child(desc),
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

        if let Some(extra) = card_data.extra_usage.as_ref() {
            let status_badge = Badge::new(if extra.enabled {
                tr!(cx, "quota.extra_usage_enabled")
            } else {
                tr!(cx, "quota.extra_usage_disabled")
            })
            .tone(if extra.enabled {
                UiTone::Ok
            } else {
                UiTone::Neutral
            })
            .compact();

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

            if let Some(detail) = extra.detail_text.clone() {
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

            if let Some(pct) = extra.spent_percent {
                extra_section = extra_section.child(build_quota_progress_bar(
                    pct,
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
        provider_id: &ProviderId,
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
            let pid = provider_id.clone();

            Button::new(
                SharedString::from(format!("usage-open-providers-{}", provider_id.as_str())),
                tr!(cx, "quota.open_providers"),
            )
            .outline()
            .size(UiSize::Sm)
            .trailing_icon(IconName::ExternalLink)
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.open_providers_section(Some(pid.clone()), cx);
            }))
        } else {
            let pid = provider_id.clone();
            let store = self.store.clone();

            Button::new(
                SharedString::from(format!("usage-retry-{}", provider_id.as_str())),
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
        let cache = self.ensure_view_cache(cx);
        let last_updated_text = format_exact_timestamp(cache.latest_checked_ms, current_ms)
            .map(|formatted| tr!(cx, "quota.last_updated", time = formatted.as_ref()))
            .unwrap_or_else(|| tr!(cx, "quota.not_checked_yet"));

        let selected_mode_idx = match cache.display_mode {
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
                store.update_prefs(|p| p.quota_display_mode = Some(next), cx);
            });
        });

        let store_for_refresh_all = self.store.clone();

        let refresh_all_btn = Button::new(
            "usage-refresh-all",
            if cache.refreshing_all {
                tr!(cx, "quota.refreshing")
            } else {
                tr!(cx, "quota.refresh_all")
            },
        )
        .outline()
        .size(UiSize::Sm)
        .icon(IconName::RefreshCw)
        .disabled(cache.refreshing_all || !cache.has_enabled_supported)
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
                                signed_in = cache.signed_in_count,
                                total = cache.cards.len()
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

        if cache.cards.is_empty() {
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

            for card_data in &cache.cards {
                list = list.child(self.render_provider_card(
                    card_data,
                    cache.display_mode,
                    current_ms,
                    cx,
                ));
            }

            root = root.child(list);
        }

        root
    }
}

#[cfg(test)]
mod tests {
    use gpui::{AppContext as _, TestAppContext};
    use tempfile::TempDir;

    use super::*;
    use crate::app_runtime::AppRuntime;
    use crate::views::test_support::{init_test_app, mount_main_view};

    #[gpui::test]
    async fn usage_view_cache_reuses_derived_cards_until_revision_or_locale_changes(
        cx: &mut TestAppContext,
    ) {
        init_test_app(cx);
        let dir = TempDir::new().unwrap();
        let runtime = AppRuntime::open_in_memory(dir.path()).unwrap();
        let (view, cx) = mount_main_view(runtime, cx);

        let store = view.read_with(cx, |v, _| v.store.clone());
        let overlays = view.read_with(cx, |v, _| v.overlays.clone());
        let panel = cx.update(|_window, app| {
            app.new(|cx| UsageSettingsPanel::new(store.clone(), overlays.clone(), cx))
        });
        let first_ptr = panel.update(cx, |p, cx| Rc::as_ptr(&p.ensure_view_cache(cx)));
        let second_ptr = panel.update(cx, |p, cx| Rc::as_ptr(&p.ensure_view_cache(cx)));
        assert_eq!(first_ptr, second_ptr);

        // Changing display mode bumps quota_revision and rebuilds the view cache.
        store.update(cx, |s, cx| {
            s.update_prefs(|p| p.quota_display_mode = Some(QuotaDisplayMode::Used), cx);
        });
        let after_mode = panel.update(cx, |p, cx| p.ensure_view_cache(cx));
        assert_ne!(Rc::as_ptr(&after_mode), first_ptr);
        assert_eq!(after_mode.display_mode, QuotaDisplayMode::Used);

        // Changing locale rebuilds translated labels even without a store revision bump.
        let before_locale_ptr = Rc::as_ptr(&after_mode);
        store.update(cx, |s, cx| s.toggle_locale(cx));
        let after_locale_ptr = panel.update(cx, |p, cx| Rc::as_ptr(&p.ensure_view_cache(cx)));
        assert_ne!(after_locale_ptr, before_locale_ptr);
    }
}
