//! Token Statistics settings panel mounted inside `SettingsDialog -> Agent -> Token Statistics`.
//!
//! Subscribes only to `token_usage_revision` and skips redraws while inactive.

mod breakdown_sessions;
mod daily_chart;
mod overview_widgets;

use chrono::{Local, NaiveDate};
use gpui::prelude::FluentBuilder;
use gpui::{
    Context, Entity, FontWeight, InteractiveElement, IntoElement, ParentElement, Render, Styled,
    Subscription, Window, div, px,
};
use nmd_chat::usage::RefreshTokenUsageOptions;
use nmd_chat_ui::{ProviderLogo, format_exact_timestamp};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::token_usage::{
    TOKEN_USAGE_DEFAULT_RANGE_DAYS, TokenUsageStatus, format_compact_token_count,
};
use nmd_ui::{
    ActiveTheme, Banner, Button, Card, Disableable, EmptyState, Icon, IconName,
    OVERLAY_PRIORITY_DIALOG, SegmentOption, SegmentedControl, Select, SelectAlign, SelectOption,
    Spinner, Theme, UiSize, UiTone,
};

use self::breakdown_sessions::{
    RecentSessionsProps, render_model_breakdown_card, render_recent_sessions_table,
};
use self::daily_chart::{DailySeriesSet, render_daily_chart};
use self::overview_widgets::{
    render_agent_usage_card, render_daily_intensity_grid, render_stat_card, render_token_mix_bar,
};
use crate::app_runtime::now_ms;
use crate::app_state::AppState;
use crate::views::token_stats_helpers::{
    TokenStatsViewModel, build_token_stats_view_model, format_agent_display_name, format_usd_cost,
};

const RANGE_DAY_OPTIONS: [u32; 4] = [1, 7, 30, 42];

#[derive(Clone, Debug, PartialEq, Eq)]
struct CachedViewModelKey {
    revision: u64,
    range_days: u32,
    selected_agent: String,
    anchor_date: NaiveDate,
}

pub(crate) struct TokenStatsSettingsPanel {
    store: Entity<AppState>,
    active: bool,
    last_revision: u64,
    range_days: u32,
    selected_agent: String,
    agent_select_open: bool,
    hidden_chart_series: DailySeriesSet,
    sessions_expanded: bool,
    cached_view_model: Option<(CachedViewModelKey, TokenStatsViewModel)>,
    _subscriptions: Vec<Subscription>,
}

impl TokenStatsSettingsPanel {
    pub(crate) fn new(store: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let initial_rev = store.read(cx).token_usage_revision();

        let store_sub = cx.observe(&store, |this, store, cx| {
            let rev = store.read(cx).token_usage_revision();

            if rev == this.last_revision {
                return;
            }

            this.last_revision = rev;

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
            active: false,
            last_revision: initial_rev,
            range_days: TOKEN_USAGE_DEFAULT_RANGE_DAYS,
            selected_agent: "all".to_string(),
            agent_select_open: false,
            hidden_chart_series: DailySeriesSet::default(),
            sessions_expanded: false,
            cached_view_model: None,
            _subscriptions: vec![store_sub, theme_sub, locale_sub],
        }
    }

    pub(crate) fn on_activated(&mut self, cx: &mut Context<Self>) {
        self.active = true;

        self.store.update(cx, |store, cx| {
            store.refresh_token_usage(
                RefreshTokenUsageOptions {
                    force: false,
                    range_days: Some(TOKEN_USAGE_DEFAULT_RANGE_DAYS),
                    include_sessions: true,
                },
                cx,
            );
        });

        cx.notify();
    }

    pub(crate) fn on_deactivated(&mut self) {
        self.active = false;
        self.agent_select_open = false;
    }

    pub(crate) fn close_popovers(&mut self, cx: &mut Context<Self>) {
        if self.agent_select_open {
            self.agent_select_open = false;

            cx.notify();
        }
    }

    fn trigger_force_refresh(&mut self, cx: &mut Context<Self>) {
        self.store.update(cx, |store, cx| {
            store.refresh_token_usage(
                RefreshTokenUsageOptions {
                    force: true,
                    range_days: Some(TOKEN_USAGE_DEFAULT_RANGE_DAYS),
                    include_sessions: true,
                },
                cx,
            );
        });
    }
}

impl Render for TokenStatsSettingsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let locale = cx.global::<UiLocale>().0;
        let anchor_date = Local::now().date_naive();

        let (
            snapshot_status,
            snapshot_updated_at_ms,
            snapshot_sessions_loaded,
            snapshot_error,
            is_fetching,
            revision,
        ) = {
            let state = self.store.read(cx);
            let snap = state.token_usage();

            (
                snap.status,
                snap.updated_at_ms,
                snap.sessions_loaded,
                snap.error.clone(),
                state.is_refreshing_token_usage(),
                state.token_usage_revision(),
            )
        };

        let cache_key = CachedViewModelKey {
            revision,
            range_days: self.range_days,
            selected_agent: self.selected_agent.clone(),
            anchor_date,
        };

        let cache_hit = self
            .cached_view_model
            .as_ref()
            .is_some_and(|(key, _)| *key == cache_key);

        if !cache_hit {
            let vm = {
                let state = self.store.read(cx);

                build_token_stats_view_model(
                    state.token_usage(),
                    self.range_days,
                    &self.selected_agent,
                    anchor_date,
                )
            };

            self.cached_view_model = Some((cache_key, vm));
        }

        let view_model = &self
            .cached_view_model
            .as_ref()
            .expect("view model just populated")
            .1;

        let has_any_snapshot_data = snapshot_updated_at_ms.is_some();

        let has_visible_tokens =
            view_model.totals.total_tokens > 0 || !view_model.recent_sessions.is_empty();

        let last_updated_text = snapshot_updated_at_ms
            .and_then(|ms| format_exact_timestamp(ms, now_ms()))
            .map(|time| tr!(cx, "token_usage.last_updated", time = time.as_ref()))
            .unwrap_or_else(|| tr!(cx, "token_usage.not_scanned_yet"));

        let selected_range_idx = RANGE_DAY_OPTIONS
            .iter()
            .position(|&days| days == self.range_days)
            .unwrap_or(RANGE_DAY_OPTIONS.len() - 1);

        let range_control = SegmentedControl::new(
            "token-stats-range-control",
            RANGE_DAY_OPTIONS
                .iter()
                .map(|&days| {
                    let label = if days == 1 {
                        tr!(cx, "token_usage.range_today_label")
                    } else {
                        tr!(cx, "token_usage.range_days_label", days = days)
                    };

                    SegmentOption::text(label)
                })
                .collect(),
            selected_range_idx,
        )
        .compact(true)
        .on_select(cx.listener(|this, &idx: &usize, _window, cx| {
            if let Some(&days) = RANGE_DAY_OPTIONS.get(idx)
                && this.range_days != days
            {
                this.range_days = days;

                cx.notify();
            }
        }));

        // Build agent filter options: Overview ("all") + detected agents.
        let mut agent_values = vec!["all".to_string()];

        let mut agent_options = vec![
            SelectOption::new(tr!(cx, "token_usage.overview_label"))
                .leading_icon(IconName::BarChart3),
        ];

        for agent in &view_model.available_agents {
            let logo = ProviderLogo::from_icon_key(agent);

            agent_values.push(agent.clone());

            agent_options.push(
                SelectOption::new(format_agent_display_name(agent))
                    .leading_svg_path(ProviderLogo::asset_path_or_fallback(logo)),
            );
        }

        let selected_agent_idx = agent_values
            .iter()
            .position(|val| val.eq_ignore_ascii_case(&view_model.effective_agent))
            .unwrap_or(0);

        let agent_values_for_select = agent_values;

        let agent_select = Select::new(
            "token-stats-agent-select",
            agent_options,
            selected_agent_idx,
            self.agent_select_open,
        )
        .align(SelectAlign::Right)
        .min_width(px(148.0))
        .priority(OVERLAY_PRIORITY_DIALOG + 5)
        .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
            if this.agent_select_open != open {
                this.agent_select_open = open;

                cx.notify();
            }
        }))
        .on_select(cx.listener(move |this, &idx: &usize, _window, cx| {
            let mut changed = this.agent_select_open;

            this.agent_select_open = false;

            if let Some(value) = agent_values_for_select.get(idx)
                && this.selected_agent != *value
            {
                this.selected_agent = value.clone();
                changed = true;
            }

            if changed {
                cx.notify();
            }
        }));

        let refresh_btn = Button::new(
            "token-stats-refresh",
            if is_fetching {
                tr!(cx, "token_usage.refreshing")
            } else {
                tr!(cx, "token_usage.refresh")
            },
        )
        .outline()
        .size(UiSize::Sm)
        .icon(IconName::RefreshCw)
        .disabled(is_fetching)
        .on_click(cx.listener(|this, _event, _window, cx| {
            this.trigger_force_refresh(cx);
        }));

        let toolbar = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .child(last_updated_text),
                    )
                    .child("·")
                    .child(tr!(cx, "token_usage.source_hint")),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.0))
                    .child(range_control)
                    .child(agent_select)
                    .child(refresh_btn),
            );

        let mut root = div()
            .id("settings-token-stats-section")
            .debug_selector(|| "settings-token-stats-section".to_string())
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(toolbar);

        if snapshot_status == TokenUsageStatus::Error
            && has_any_snapshot_data
            && let Some(err) = snapshot_error.as_deref()
        {
            root = root.child(
                Banner::new(
                    UiTone::Warn,
                    tr!(cx, "token_usage.retained_error", error = err),
                )
                .icon(IconName::TriangleAlert)
                .compact(),
            );
        }

        if snapshot_status == TokenUsageStatus::Unavailable && !has_any_snapshot_data {
            root = root.child(
                Card::new().hairline().padding(24.0).child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(12.0))
                        .child(
                            EmptyState::new(
                                IconName::Terminal,
                                tr!(cx, "token_usage.unavailable_title"),
                            )
                            .description(tr!(cx, "token_usage.unavailable_desc")),
                        )
                        .child(
                            Button::new(
                                "token-stats-unavailable-retry",
                                tr!(cx, "token_usage.retry"),
                            )
                            .outline()
                            .size(UiSize::Sm)
                            .icon(IconName::RefreshCw)
                            .on_click(cx.listener(
                                |this, _event, _window, cx| {
                                    this.trigger_force_refresh(cx);
                                },
                            )),
                        ),
                ),
            );

            return root;
        }

        if snapshot_status == TokenUsageStatus::Error && !has_any_snapshot_data {
            root = root.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .px(px(14.0))
                    .py(px(12.0))
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(theme.danger.opacity(0.28))
                    .bg(theme.danger.opacity(0.08))
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap(px(10.0))
                            .min_w_0()
                            .child(
                                Icon::new(IconName::CircleAlert)
                                    .size(px(15.0))
                                    .color(theme.danger),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.fg_primary)
                                            .child(tr!(cx, "token_usage.error_title")),
                                    )
                                    .when_some(snapshot_error.clone(), |el, err| {
                                        el.child(
                                            div()
                                                .text_size(px(11.0))
                                                .text_color(theme.fg_muted)
                                                .child(err),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        Button::new("token-stats-error-retry", tr!(cx, "token_usage.retry"))
                            .outline()
                            .size(UiSize::Sm)
                            .icon(IconName::RefreshCw)
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.trigger_force_refresh(cx);
                            })),
                    ),
            );

            return root;
        }

        if is_fetching && !has_any_snapshot_data {
            root = root.child(
                Card::new().hairline().padding(28.0).child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(8.0))
                        .child(Spinner::new().size(px(20.0)).color(theme.fg_muted))
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.fg_primary)
                                .child(tr!(cx, "token_usage.loading_title")),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(theme.fg_muted)
                                .child(tr!(cx, "token_usage.loading_desc")),
                        ),
                ),
            );

            return root;
        }

        let is_today_range = self.range_days == 1;

        if !has_visible_tokens {
            let (empty_title, empty_desc) = if is_today_range {
                (
                    tr!(cx, "token_usage.popover_empty_title"),
                    tr!(cx, "token_usage.popover_empty_desc"),
                )
            } else {
                (
                    tr!(cx, "token_usage.empty_title"),
                    tr!(cx, "token_usage.empty_desc"),
                )
            };

            root =
                root.child(Card::new().hairline().padding(24.0).child(
                    EmptyState::new(IconName::BarChart3, empty_title).description(empty_desc),
                ));

            return root;
        }

        // 4 KPI cards across the Settings content width.
        let today_hint = (!is_today_range && view_model.today_tokens > 0).then(|| {
            tr!(
                cx,
                "token_usage.kpi_today_hint",
                tokens = format_compact_token_count(view_model.today_tokens)
            )
        });

        let cache_share_text = match view_model.cache_share {
            Some(ratio) => format!("{}%", (ratio * 100.0).round() as u32),
            None => tr!(cx, "token_usage.not_available").to_string(),
        };

        let kpi_row = div()
            .flex()
            .items_stretch()
            .gap(px(10.0))
            .w_full()
            .child(
                div()
                    .flex()
                    .items_stretch()
                    .flex_1()
                    .min_w_0()
                    .child(render_stat_card(
                        "total-tokens",
                        tr!(cx, "token_usage.kpi_total_tokens"),
                        format_compact_token_count(view_model.totals.total_tokens),
                        today_hint,
                        IconName::Sparkles,
                        &theme,
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_stretch()
                    .flex_1()
                    .min_w_0()
                    .child(render_stat_card(
                        "est-cost",
                        tr!(cx, "token_usage.kpi_est_cost"),
                        format_usd_cost(view_model.totals.total_cost),
                        None,
                        IconName::Coins,
                        &theme,
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_stretch()
                    .flex_1()
                    .min_w_0()
                    .child(render_stat_card(
                        "active-days",
                        tr!(cx, "token_usage.kpi_active_days"),
                        view_model.active_days.to_string(),
                        None,
                        IconName::CalendarDays,
                        &theme,
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_stretch()
                    .flex_1()
                    .min_w_0()
                    .child(render_stat_card(
                        "cache-share",
                        tr!(cx, "token_usage.kpi_cache_share"),
                        cache_share_text,
                        None,
                        IconName::DatabaseZap,
                        &theme,
                    )),
            );

        root = root.child(kpi_row);

        // Overview row: multi-day ranges pair Heatmap (~58%) + Token mix (~42%);
        // Today-only view omits the multi-day heatmap and gives Token mix full width.
        if is_today_range {
            root = root.child(
                div()
                    .debug_selector(|| "token-stats-token-mix-full".to_string())
                    .w_full()
                    .child(render_token_mix_bar(&view_model.totals, cx)),
            );
        } else {
            let overview_row = div()
                .flex()
                .items_stretch()
                .gap(px(12.0))
                .w_full()
                .child(
                    div()
                        .debug_selector(|| "token-stats-heatmap-card".to_string())
                        .flex()
                        .items_stretch()
                        .flex_grow(1.2)
                        .flex_basis(px(0.0))
                        .min_w_0()
                        .child(render_daily_intensity_grid(
                            &view_model.heatmap_days,
                            view_model.best_day.as_ref(),
                            self.range_days,
                            locale,
                            cx,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .items_stretch()
                        .flex_grow(0.8)
                        .flex_basis(px(0.0))
                        .min_w_0()
                        .child(render_token_mix_bar(&view_model.totals, cx)),
                );

            root = root.child(overview_row);
        }

        // 10-day stacked daily chart.
        let panel_weak_chart = cx.weak_entity();

        root = root.child(render_daily_chart(
            &view_model.chart_days,
            self.hidden_chart_series,
            cx,
            move |series_key, _window, cx| {
                let _ = panel_weak_chart.update(cx, |this, cx| {
                    this.hidden_chart_series.toggle(series_key);

                    cx.notify();
                });
            },
        ));

        // Agent breakdown section (only on Overview when agents are present).
        if view_model.effective_agent == "all" && !view_model.agent_rows.is_empty() {
            let mut section_header = div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.fg_primary)
                                .child(tr!(cx, "token_usage.providers_section_title")),
                        )
                        .child(
                            div()
                                .mt(px(2.0))
                                .text_size(px(11.0))
                                .text_color(theme.fg_muted)
                                .child(tr!(
                                    cx,
                                    "token_usage.providers_summary",
                                    count = view_model.agent_rows.len()
                                )),
                        ),
                );

            if snapshot_sessions_loaded {
                let badge_text = if view_model.recent_sessions.len() == 1 {
                    tr!(cx, "token_usage.sessions_badge_one")
                } else {
                    tr!(
                        cx,
                        "token_usage.sessions_badge_other",
                        count = view_model.recent_sessions.len()
                    )
                };

                section_header = section_header.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .px(px(8.0))
                        .py(px(2.0))
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_frame)
                        .text_size(px(10.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_muted)
                        .child(
                            Icon::new(IconName::Activity)
                                .size(px(11.0))
                                .color(theme.fg_muted),
                        )
                        .child(badge_text),
                );
            }

            let mut cards_grid = div().flex().flex_col().gap(px(10.0));

            for (pair_idx, pair) in view_model.agent_rows.chunks(2).enumerate() {
                let mut pair_row = div().flex().items_stretch().gap(px(10.0)).w_full();

                for (sub_idx, row) in pair.iter().enumerate() {
                    let panel_weak = cx.weak_entity();

                    pair_row = pair_row.child(render_agent_usage_card(
                        pair_idx * 2 + sub_idx,
                        row,
                        cx,
                        move |agent, _window, cx| {
                            let _ = panel_weak.update(cx, |this, cx| {
                                if this.selected_agent != agent {
                                    this.selected_agent = agent;

                                    cx.notify();
                                }
                            });
                        },
                    ));
                }

                if pair.len() == 1 {
                    pair_row = pair_row.child(div().flex_1());
                }

                cards_grid = cards_grid.child(pair_row);
            }

            root = root.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(section_header)
                    .child(cards_grid),
            );
        }

        // Model breakdown Top 8.
        if let Some(model_card) =
            render_model_breakdown_card(&view_model.model_rows, view_model.top_model.as_deref(), cx)
        {
            root = root.child(model_card);
        }

        // Recent sessions table.
        let panel_weak_sessions = cx.weak_entity();

        root = root.child(render_recent_sessions_table(
            &RecentSessionsProps {
                sessions: &view_model.recent_sessions,
                sessions_loaded: snapshot_sessions_loaded,
                is_loading_sessions: is_fetching,
                cache_share: view_model.cache_share,
                expanded: self.sessions_expanded,
                locale,
            },
            cx,
            move |_window, cx| {
                let _ = panel_weak_sessions.update(cx, |this, cx| {
                    this.sessions_expanded = !this.sessions_expanded;

                    cx.notify();
                });
            },
        ));

        root
    }
}

#[cfg(test)]
mod tests {
    use chrono::Days;
    use gpui::{
        AppContext, Context, Entity, IntoElement, Modifiers, ParentElement, Render, Styled,
        TestAppContext, Window, WindowAppearance, div, px,
    };
    use nmd_i18n::{ResolvedLocale, UiLocale};
    use nmd_protocol::token_usage::{
        TokenUsageAgentBreakdown, TokenUsageDayEntry, TokenUsageModelBreakdown,
        TokenUsageSessionEntry, TokenUsageSnapshot, TokenUsageStatus, TokenUsageTotals,
    };
    use tempfile::TempDir;

    use super::*;
    use crate::app_runtime::AppRuntime;

    struct TokenStatsTestHost {
        panel: Entity<TokenStatsSettingsPanel>,
    }

    impl Render for TokenStatsTestHost {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().w(px(740.0)).p(px(16.0)).child(self.panel.clone())
        }
    }

    #[gpui::test]
    async fn kpi_total_card_avoids_label_truncation_and_today_range_filters_to_today(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            nmd_ui::init(cx, WindowAppearance::Light);
            UiLocale::init(cx, ResolvedLocale::En);
        });

        let temp_dir = TempDir::new().expect("create temp dir");
        let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

        let hydrated = bridge
            .hydrate_initial_state()
            .expect("hydrate initial state");

        let store = cx.update(|cx| {
            cx.new(|cx| AppState::hydrate(bridge.clone(), hydrated, WindowAppearance::Light, cx))
        });

        let today = Local::now().date_naive();

        let yesterday = today.checked_sub_days(Days::new(1)).unwrap_or(today);

        let today_str = today.format("%Y-%m-%d").to_string();
        let yesterday_str = yesterday.format("%Y-%m-%d").to_string();

        let snapshot = TokenUsageSnapshot {
            status: TokenUsageStatus::Ok,
            range_days: 42,
            timezone: "UTC".to_string(),
            since_date: yesterday_str.clone(),
            daily: vec![
                TokenUsageDayEntry {
                    date: yesterday_str.clone(),
                    input_tokens: 50_000_000,
                    output_tokens: 5_000_000,
                    cache_creation_tokens: 0,
                    cache_read_tokens: 3_398_300_000,
                    total_tokens: 3_453_300_000,
                    total_cost: 600.0,
                    agents: vec![TokenUsageAgentBreakdown {
                        agent: "codex".to_string(),
                        input_tokens: 50_000_000,
                        output_tokens: 5_000_000,
                        cache_creation_tokens: 0,
                        cache_read_tokens: 3_398_300_000,
                        total_tokens: 3_453_300_000,
                        total_cost: 600.0,
                        models_used: vec!["gpt-5".to_string()],
                        model_breakdowns: vec![TokenUsageModelBreakdown {
                            model_name: "gpt-5".to_string(),
                            input_tokens: 50_000_000,
                            output_tokens: 5_000_000,
                            cache_creation_tokens: 0,
                            cache_read_tokens: 3_398_300_000,
                            total_tokens: 3_453_300_000,
                            cost: 600.0,
                        }],
                    }],
                    models_used: vec!["gpt-5".to_string()],
                    model_breakdowns: vec![TokenUsageModelBreakdown {
                        model_name: "gpt-5".to_string(),
                        input_tokens: 50_000_000,
                        output_tokens: 5_000_000,
                        cache_creation_tokens: 0,
                        cache_read_tokens: 3_398_300_000,
                        total_tokens: 3_453_300_000,
                        cost: 600.0,
                    }],
                },
                TokenUsageDayEntry {
                    date: today_str.clone(),
                    input_tokens: 15_000_000,
                    output_tokens: 2_800_000,
                    cache_creation_tokens: 0,
                    cache_read_tokens: 28_900_000,
                    total_tokens: 46_700_000,
                    total_cost: 48.32,
                    agents: vec![TokenUsageAgentBreakdown {
                        agent: "claude".to_string(),
                        input_tokens: 15_000_000,
                        output_tokens: 2_800_000,
                        cache_creation_tokens: 0,
                        cache_read_tokens: 28_900_000,
                        total_tokens: 46_700_000,
                        total_cost: 48.32,
                        models_used: vec!["claude-sonnet-4-5".to_string()],
                        model_breakdowns: vec![TokenUsageModelBreakdown {
                            model_name: "claude-sonnet-4-5".to_string(),
                            input_tokens: 15_000_000,
                            output_tokens: 2_800_000,
                            cache_creation_tokens: 0,
                            cache_read_tokens: 28_900_000,
                            total_tokens: 46_700_000,
                            cost: 48.32,
                        }],
                    }],
                    models_used: vec!["claude-sonnet-4-5".to_string()],
                    model_breakdowns: vec![TokenUsageModelBreakdown {
                        model_name: "claude-sonnet-4-5".to_string(),
                        input_tokens: 15_000_000,
                        output_tokens: 2_800_000,
                        cache_creation_tokens: 0,
                        cache_read_tokens: 28_900_000,
                        total_tokens: 46_700_000,
                        cost: 48.32,
                    }],
                },
            ],
            totals: TokenUsageTotals {
                input_tokens: 65_000_000,
                output_tokens: 7_800_000,
                cache_creation_tokens: 0,
                cache_read_tokens: 3_427_200_000,
                total_tokens: 3_500_000_000,
                total_cost: 648.32,
            },
            sessions: vec![
                TokenUsageSessionEntry {
                    session_id: "today-session".to_string(),
                    agent: "claude".to_string(),
                    last_activity_at: Some(today_str.clone()),
                    total_tokens: 46_700_000,
                    ..TokenUsageSessionEntry::default()
                },
                TokenUsageSessionEntry {
                    session_id: "yesterday-session".to_string(),
                    agent: "codex".to_string(),
                    last_activity_at: Some(yesterday_str),
                    total_tokens: 3_453_300_000,
                    ..TokenUsageSessionEntry::default()
                },
            ],
            sessions_loaded: true,
            checked_at_ms: 1_765_800_000_000,
            updated_at_ms: Some(1_765_800_000_000),
            unavailable_reason: None,
            error: None,
            retry_at_ms: None,
        };

        store.update(cx, |s, cx| {
            s.apply_token_usage(snapshot, cx);
        });

        let panel = cx.update(|cx| cx.new(|cx| TokenStatsSettingsPanel::new(store.clone(), cx)));

        let (_host, visual_cx) = cx.add_window_view(|_window, _cx| TokenStatsTestHost {
            panel: panel.clone(),
        });

        visual_cx.run_until_parked();

        // In default multi-day view, "Total tokens" must render untruncated alongside "Today 46.7M",
        // and all 4 KPI cards must stretch to equal height.
        let total_label = visual_cx
            .debug_bounds("token-stats-kpi-label:total-tokens")
            .expect("total tokens label bounds");

        let today_hint = visual_cx
            .debug_bounds("token-stats-kpi-hint:total-tokens")
            .expect("today hint badge bounds");

        assert!(
            f32::from(total_label.size.width) >= 55.0,
            "Total tokens label must not be squeezed/truncated by the Today hint pill, got width={}",
            f32::from(total_label.size.width)
        );
        assert!(
            f32::from(today_hint.origin.y) >= f32::from(total_label.bottom()) - 1.0
                || f32::from(today_hint.origin.x) >= f32::from(total_label.right()) - 1.0,
            "Today hint pill must sit clear of the Total tokens label (label={total_label:?}, hint={today_hint:?})"
        );

        let card_total = visual_cx
            .debug_bounds("token-stats-kpi-card:total-tokens")
            .expect("total card bounds");

        let card_cost = visual_cx
            .debug_bounds("token-stats-kpi-card:est-cost")
            .expect("cost card bounds");

        assert!(
            (f32::from(card_total.size.height) - f32::from(card_cost.size.height)).abs() <= 1.0,
            "all KPI cards must share uniform height when Today hint wraps (total={}, cost={})",
            f32::from(card_total.size.height),
            f32::from(card_cost.size.height)
        );
        assert!(
            visual_cx.debug_bounds("token-stats-heatmap-card").is_some(),
            "multi-day view must mount the daily intensity heatmap"
        );

        let heatmap_42d = visual_cx
            .debug_bounds("token-stats-heatmap-surface")
            .expect("42D heatmap card surface bounds");

        let token_mix_42d = visual_cx
            .debug_bounds("token-stats-token-mix-surface")
            .expect("42D token mix card surface bounds");

        assert!(
            (f32::from(heatmap_42d.size.height) - f32::from(token_mix_42d.size.height)).abs()
                <= 1.0,
            "Daily intensity and Token mix cards must match height in 42D (heatmap={}, token_mix={})",
            f32::from(heatmap_42d.size.height),
            f32::from(token_mix_42d.size.height)
        );

        // Switching to 7D (1 heatmap row vs wrapped Token mix card) must also keep both cards equal height.
        let range_7d_segment = visual_cx
            .debug_bounds("segmented-item:token-stats-range-control:1")
            .expect("7D range segment bounds");

        visual_cx.simulate_click(range_7d_segment.center(), Modifiers::none());
        visual_cx.run_until_parked();

        let heatmap_7d = visual_cx
            .debug_bounds("token-stats-heatmap-surface")
            .expect("7D heatmap card surface bounds");

        let token_mix_7d = visual_cx
            .debug_bounds("token-stats-token-mix-surface")
            .expect("7D token mix card surface bounds");

        assert!(
            (f32::from(heatmap_7d.size.height) - f32::from(token_mix_7d.size.height)).abs() <= 1.0,
            "Daily intensity and Token mix cards must match height in 7D (heatmap={}, token_mix={})",
            f32::from(heatmap_7d.size.height),
            f32::from(token_mix_7d.size.height)
        );

        // Clicking segment 0 ("Today") switches to 1-day mode showing only today's data.
        let today_segment = visual_cx
            .debug_bounds("segmented-item:token-stats-range-control:0")
            .expect("Today range segment bounds");

        visual_cx.simulate_click(today_segment.center(), Modifiers::none());
        visual_cx.run_until_parked();

        assert!(
            visual_cx
                .debug_bounds("token-stats-kpi-hint:total-tokens")
                .is_none(),
            "Today view must hide the redundant Today hint badge"
        );
        assert!(
            visual_cx.debug_bounds("token-stats-heatmap-card").is_none(),
            "Today view must omit the multi-day intensity heatmap"
        );
        assert!(
            visual_cx
                .debug_bounds("token-stats-token-mix-full")
                .is_some(),
            "Today view must mount full-width Token mix card"
        );

        panel.read_with(visual_cx, |panel, _| {
            assert_eq!(panel.range_days, 1);

            let (_, vm) = panel
                .cached_view_model
                .as_ref()
                .expect("cached view model for Today");

            assert_eq!(vm.totals.total_tokens, 46_700_000);
            assert_eq!(vm.active_days, 1);
            assert_eq!(vm.chart_days.len(), 1);
            assert_eq!(vm.agent_rows.len(), 1);
            assert_eq!(vm.agent_rows[0].agent, "claude");
            assert_eq!(vm.recent_sessions.len(), 1);
            assert_eq!(vm.recent_sessions[0].session_id, "today-session");
        });
    }
}
