//! Model breakdown progress list and expandable recent sessions table.

use gpui::{
    AnyElement, App, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px, relative,
};
use nmd_chat_ui::{ProviderIcon, ProviderLogo};
use nmd_i18n::{ResolvedLocale, tr};
use nmd_protocol::token_usage::{TokenUsageSessionEntry, format_compact_token_count};
use nmd_ui::{ActiveTheme, Card, Spinner, tooltip_text};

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

    let mut list = div().flex().flex_col().gap(px(12.0));

    for row in rows.iter().take(MAX_MODEL_ROWS) {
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

        list = list.child(
            div()
                .flex()
                .flex_col()
                .gap(px(5.0))
                .child(
                    div()
                        .flex()
                        .items_baseline()
                        .justify_between()
                        .gap(px(12.0))
                        .text_size(px(12.0))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.fg_primary)
                                .child(row.model_name.clone()),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_family(theme.mono_font_family.clone())
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.fg_primary)
                                .child(format_compact_token_count(row.total_tokens)),
                        ),
                )
                .child(
                    div()
                        .h(px(6.0))
                        .w_full()
                        .rounded_full()
                        .overflow_hidden()
                        .bg(theme.bg_control)
                        .child(
                            div()
                                .h_full()
                                .w(relative(bar_ratio))
                                .rounded_full()
                                .bg(theme.accent.opacity(0.80)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(format!(
                            "{} · {}",
                            tr!(cx, "token_usage.model_share_label", pct = share_pct),
                            active_days_text
                        ))
                        .child(
                            div()
                                .font_family(theme.mono_font_family.clone())
                                .child(format_usd_cost(row.cost)),
                        ),
                ),
        );
    }

    Some(
        Card::new()
            .hairline()
            .padding(14.0)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .mb(px(12.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.fg_primary)
                                    .child(tr!(cx, "token_usage.by_model_title")),
                            )
                            .child(
                                div()
                                    .mt(px(2.0))
                                    .text_size(px(11.0))
                                    .text_color(theme.fg_muted)
                                    .child(format!(
                                        "{} {top_label}",
                                        tr!(cx, "token_usage.by_model_top_label")
                                    )),
                            ),
                    )
                    .child(list),
            )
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
    let sessions_loaded = props.sessions_loaded;
    let is_loading_sessions = props.is_loading_sessions;
    let cache_share = props.cache_share;
    let expanded = props.expanded;
    let locale = props.locale;
    let theme = cx.theme();

    let visible_count = if expanded {
        sessions.len()
    } else {
        sessions.len().min(INITIAL_VISIBLE_SESSIONS)
    };

    let visible_sessions = &sessions[..visible_count];
    let has_more = sessions.len() > INITIAL_VISIBLE_SESSIONS;

    let cache_pct_label = match cache_share {
        Some(ratio) => format!("{}%", (ratio * 100.0).round() as u32),
        None => tr!(cx, "token_usage.not_available").to_string(),
    };

    let mut header = div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .mb(px(12.0))
        .child(
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.fg_primary)
                        .child(tr!(cx, "token_usage.recent_sessions_title")),
                )
                .child(
                    div()
                        .mt(px(2.0))
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(tr!(
                            cx,
                            "token_usage.recent_sessions_desc",
                            cache_pct = cache_pct_label
                        )),
                ),
        );

    if sessions_loaded {
        let badge_text = if sessions.len() == 1 {
            tr!(cx, "token_usage.sessions_badge_one")
        } else {
            tr!(
                cx,
                "token_usage.sessions_badge_other",
                count = sessions.len()
            )
        };

        header = header.child(
            div()
                .flex_shrink_0()
                .px(px(8.0))
                .py(px(2.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_panel)
                .font_family(theme.mono_font_family.clone())
                .text_size(px(10.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_muted)
                .child(badge_text),
        );
    }

    let body: AnyElement = if is_loading_sessions && !sessions_loaded {
        div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .py(px(12.0))
            .text_size(px(12.0))
            .text_color(theme.fg_muted)
            .child(Spinner::new().size(px(13.0)).color(theme.fg_muted))
            .child(tr!(cx, "token_usage.recent_sessions_loading"))
            .into_any_element()
    } else if visible_sessions.is_empty() {
        div()
            .py(px(10.0))
            .text_size(px(12.0))
            .text_color(theme.fg_muted)
            .child(tr!(cx, "token_usage.recent_sessions_empty"))
            .into_any_element()
    } else {
        let mut table = div().flex().flex_col().w_full();

        // Column header row.
        table = table.child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .py(px(7.0))
                .border_b_1()
                .border_color(theme.border_subtle)
                .text_size(px(11.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_muted)
                .child(
                    div()
                        .w(px(92.0))
                        .flex_shrink_0()
                        .child(tr!(cx, "token_usage.session_col_last_active")),
                )
                .child(
                    div()
                        .w(px(116.0))
                        .flex_shrink_0()
                        .child(tr!(cx, "token_usage.session_col_agent")),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(tr!(cx, "token_usage.session_col_model")),
                )
                .child(
                    div()
                        .w(px(54.0))
                        .flex_shrink_0()
                        .flex()
                        .justify_end()
                        .child(tr!(cx, "token_usage.session_col_input")),
                )
                .child(
                    div()
                        .w(px(54.0))
                        .flex_shrink_0()
                        .flex()
                        .justify_end()
                        .child(tr!(cx, "token_usage.session_col_output")),
                )
                .child(
                    div()
                        .w(px(54.0))
                        .flex_shrink_0()
                        .flex()
                        .justify_end()
                        .child(tr!(cx, "token_usage.session_col_cache")),
                )
                .child(
                    div()
                        .w(px(58.0))
                        .flex_shrink_0()
                        .flex()
                        .justify_end()
                        .child(tr!(cx, "token_usage.session_col_cost")),
                ),
        );

        let last_idx = visible_sessions.len().saturating_sub(1);

        for (idx, session) in visible_sessions.iter().enumerate() {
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

            let models_tooltip = if session.models_used.is_empty() {
                None
            } else {
                Some(session.models_used.join(", "))
            };

            let mut model_cell = div()
                .id(("token-session-model", idx))
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(theme.fg_muted)
                .child(model_text);

            if let Some(tip) = models_tooltip {
                model_cell = model_cell.tooltip(tooltip_text(tip));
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
                            locale,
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
                .child(
                    div()
                        .w(px(54.0))
                        .flex_shrink_0()
                        .flex()
                        .justify_end()
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(format_compact_token_count(session.input_tokens)),
                )
                .child(
                    div()
                        .w(px(54.0))
                        .flex_shrink_0()
                        .flex()
                        .justify_end()
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(format_compact_token_count(session.output_tokens)),
                )
                .child(
                    div()
                        .w(px(54.0))
                        .flex_shrink_0()
                        .flex()
                        .justify_end()
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(format_compact_token_count(cache_total)),
                )
                .child(
                    div()
                        .w(px(58.0))
                        .flex_shrink_0()
                        .flex()
                        .justify_end()
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(11.0))
                        .text_color(theme.fg_primary)
                        .child(format_usd_cost(session.total_cost)),
                );

            if idx < last_idx {
                row = row
                    .border_b_1()
                    .border_color(theme.border_subtle.opacity(0.60));
            }

            table = table.child(row);
        }

        if has_more {
            let toggle_label = if expanded {
                format!("{INITIAL_VISIBLE_SESSIONS} / {}", sessions.len())
            } else {
                format!("+{}", sessions.len() - INITIAL_VISIBLE_SESSIONS)
            };

            let hover_border = theme.border_strong;
            let fg_primary = theme.fg_primary;

            table = table.child(
                div().flex().justify_center().mt(px(10.0)).child(
                    div()
                        .id("token-stats-sessions-expand")
                        .px(px(10.0))
                        .py(px(4.0))
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_panel)
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_muted)
                        .cursor_pointer()
                        .hover(move |style| style.border_color(hover_border).text_color(fg_primary))
                        .on_click(move |_event, window, cx| {
                            on_toggle_expand(window, cx);
                        })
                        .child(toggle_label),
                ),
            );
        }

        table.into_any_element()
    };

    Card::new()
        .hairline()
        .padding(14.0)
        .child(div().flex().flex_col().child(header).child(body))
        .into_any_element()
}
