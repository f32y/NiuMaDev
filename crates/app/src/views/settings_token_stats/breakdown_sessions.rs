//! Model breakdown progress list and expandable recent sessions table.

use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use nmd_i18n::{ResolvedLocale, tr};
use nmd_protocol::token_usage::{TokenUsageSessionEntry, format_compact_token_count};
use nmd_ui::{
    ActiveTheme, AnalyticsTableCard, ProviderIcon, ProviderLogo, RankedBarRow, RankedBreakdownCard,
    TableColumn, mono_pill, mono_table_cell, tooltip_text,
};

use crate::views::token_stats_helpers::{
    TokenModelSummaryRow, format_agent_display_name, format_session_timestamp, format_usd_cost,
};

const MAX_MODEL_ROWS: usize = 8;
const INITIAL_VISIBLE_SESSIONS: usize = 15;

pub(super) fn render_model_breakdown_card(
    rows: &[TokenModelSummaryRow],
    top_model: Option<&str>,
    cx: &App,
) -> Option<AnyElement> {
    if rows.is_empty() {
        return None;
    }

    let theme = cx.theme();
    let top_label = top_model
        .map(SharedString::from)
        .unwrap_or_else(|| tr!(cx, "token_usage.not_available"));

    let bar_rows = rows
        .iter()
        .take(MAX_MODEL_ROWS)
        .map(|row| {
            let share_pct = (row.share * 100.0).round() as u32;

            let bar_ratio = if row.total_tokens > 0 {
                (row.share as f32).clamp(0.02, 1.0)
            } else {
                0.0
            };

            let active_days_text = if row.active_days == 1 {
                tr!(cx, "token_usage.provider_active_days_one")
            } else {
                tr!(
                    cx,
                    "token_usage.provider_active_days_other",
                    days = row.active_days
                )
            };

            RankedBarRow::new(
                row.model_name.clone(),
                format_compact_token_count(row.total_tokens),
                bar_ratio,
                theme.accent.opacity(0.80),
            )
            .bar_height(px(6.0))
            .meta(
                format!(
                    "{} · {}",
                    tr!(cx, "token_usage.model_share_label", pct = share_pct),
                    active_days_text
                ),
                Some(
                    div()
                        .font_family(theme.mono_font_family.clone())
                        .child(format_usd_cost(row.cost)),
                ),
                false,
            )
        })
        .collect();

    Some(
        RankedBreakdownCard::new(
            tr!(cx, "token_usage.by_model_title"),
            format!("{} {top_label}", tr!(cx, "token_usage.by_model_top_label")),
            bar_rows,
            "",
        )
        .row_gap(px(12.0))
        .label_size(px(12.0))
        .header_margin(px(12.0))
        .into_any_element(),
    )
}

pub(super) struct RecentSessionsProps<'a> {
    pub(super) sessions: &'a [TokenUsageSessionEntry],
    pub(super) sessions_loaded: bool,
    pub(super) is_loading_sessions: bool,
    pub(super) cache_share: Option<f64>,
    pub(super) expanded: bool,
    pub(super) locale: ResolvedLocale,
}

pub(super) fn render_recent_sessions_table(
    props: &RecentSessionsProps<'_>,
    cx: &App,
    on_toggle_expand: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let sessions = props.sessions;
    let theme = cx.theme();

    let visible_count = if props.expanded {
        sessions.len()
    } else {
        sessions.len().min(INITIAL_VISIBLE_SESSIONS)
    };

    let visible_sessions = &sessions[..visible_count];
    let last_idx = visible_sessions.len().saturating_sub(1);

    let cache_pct_label = match props.cache_share {
        Some(ratio) => format!("{}%", (ratio * 100.0).round() as u32),
        None => tr!(cx, "token_usage.not_available").to_string(),
    };

    let badge = props.sessions_loaded.then(|| {
        let badge_text = if sessions.len() == 1 {
            tr!(cx, "token_usage.sessions_badge_one")
        } else {
            tr!(
                cx,
                "token_usage.sessions_badge_other",
                count = sessions.len()
            )
        };

        mono_pill(badge_text, theme.fg_muted, theme).into_any_element()
    });

    let rows = visible_sessions
        .iter()
        .enumerate()
        .map(|(idx, session)| {
            let cache_total = session
                .cache_read_tokens
                .saturating_add(session.cache_creation_tokens);
            let logo = ProviderLogo::from_icon_key(&session.agent);

            let model_text = match session.models_used.first() {
                Some(primary) if session.models_used.len() > 1 => {
                    format!("{primary} +{}", session.models_used.len() - 1)
                }
                Some(primary) => primary.clone(),
                None => tr!(cx, "token_usage.unknown_model").to_string(),
            };

            let mut model_cell = div()
                .id(("token-session-model", idx))
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(theme.fg_muted)
                .child(model_text);

            if !session.models_used.is_empty() {
                model_cell = model_cell.tooltip(tooltip_text(session.models_used.join(", ")));
            }

            let mut row = div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .py(px(7.0))
                .text_size(px(11.5))
                .child(
                    div()
                        .w(px(92.0))
                        .flex_shrink_0()
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .truncate()
                        .child(format_session_timestamp(
                            session.last_activity_at.as_deref(),
                            props.locale,
                        )),
                )
                .child(
                    div()
                        .w(px(116.0))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .min_w_0()
                        .child(ProviderIcon::new(logo).size(px(13.0)).color(theme.fg_muted))
                        .child(
                            div()
                                .truncate()
                                .text_color(theme.fg_primary)
                                .child(format_agent_display_name(&session.agent)),
                        ),
                )
                .child(model_cell)
                .child(mono_table_cell(
                    px(54.0),
                    format_compact_token_count(session.input_tokens),
                    theme.fg_muted,
                    theme,
                ))
                .child(mono_table_cell(
                    px(54.0),
                    format_compact_token_count(session.output_tokens),
                    theme.fg_muted,
                    theme,
                ))
                .child(mono_table_cell(
                    px(54.0),
                    format_compact_token_count(cache_total),
                    theme.fg_muted,
                    theme,
                ))
                .child(mono_table_cell(
                    px(58.0),
                    format_usd_cost(session.total_cost),
                    theme.fg_primary,
                    theme,
                ));

            if idx < last_idx {
                row = row
                    .border_b_1()
                    .border_color(theme.border_subtle.opacity(0.60));
            }

            row.into_any_element()
        })
        .collect();

    let columns = vec![
        TableColumn::fixed(tr!(cx, "token_usage.session_col_last_active"), px(92.0)),
        TableColumn::fixed(tr!(cx, "token_usage.session_col_agent"), px(116.0)),
        TableColumn::flex(tr!(cx, "token_usage.session_col_model")),
        TableColumn::numeric(tr!(cx, "token_usage.session_col_input"), px(54.0)),
        TableColumn::numeric(tr!(cx, "token_usage.session_col_output"), px(54.0)),
        TableColumn::numeric(tr!(cx, "token_usage.session_col_cache"), px(54.0)),
        TableColumn::numeric(tr!(cx, "token_usage.session_col_cost"), px(58.0)),
    ];

    AnalyticsTableCard::new(
        tr!(cx, "token_usage.recent_sessions_title"),
        tr!(
            cx,
            "token_usage.recent_sessions_desc",
            cache_pct = cache_pct_label
        ),
        columns,
        rows,
        tr!(cx, "token_usage.recent_sessions_empty"),
    )
    .trailing(badge)
    .loading(
        (props.is_loading_sessions && !props.sessions_loaded)
            .then(|| tr!(cx, "token_usage.recent_sessions_loading")),
    )
    .header_margin(px(12.0))
    .expand_toggle(
        "token-stats-sessions-expand",
        sessions.len(),
        INITIAL_VISIBLE_SESSIONS,
        props.expanded,
        on_toggle_expand,
    )
    .into_any_element()
}
