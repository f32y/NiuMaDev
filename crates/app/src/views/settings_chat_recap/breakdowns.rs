//! KPI cards and breakdown sections (Harnesses, Tool Types, Workspaces, Models, Top Sessions).

use gpui::{
    AnyElement, App, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use nmd_base::format::{format_compact_tokens, format_integer_grouped};
use nmd_base::id::WorkspaceId;
use nmd_i18n::tr;
use nmd_protocol::chat_recap::{
    RecapCoreSummary, RecapHarnessRow, RecapModelRow, RecapSessionRow, RecapToolNameRow,
    RecapToolTypeRow, RecapWorkspaceRow,
};
use nmd_ui::{
    ActiveTheme, AnalyticsTableCard, Card, IconName, MetricCard, ProviderIcon, ProviderLogo,
    ProviderShareCard, RankedBarRow, RankedBreakdownCard, TableColumn, Theme,
    analytics_card_header, mono_pill, mono_table_cell, tooltip_text,
};

use super::helpers::tool_type_label;
use crate::app_state::display_chat_title;

const INITIAL_VISIBLE_SESSIONS: usize = 8;

pub(super) struct KpiCardProps {
    pub(super) debug_key: &'static str,
    pub(super) label: SharedString,
    pub(super) value: String,
    pub(super) hint: Option<SharedString>,
    pub(super) delta: Option<(String, i32)>,
    pub(super) icon: IconName,
}

pub(super) fn render_kpi_card(props: KpiCardProps, _theme: &Theme) -> AnyElement {
    MetricCard::new(props.icon, props.value, props.label)
        .hint(props.hint)
        .delta(props.delta.map(|(text, pct)| (text.into(), pct)))
        .compact(true)
        .card_debug_selector(format!("chat-recap-kpi:{}", props.debug_key))
        .into_any_element()
}

pub(super) fn render_harness_breakdown(
    harnesses: &[RecapHarnessRow],
    selected_filter: Option<&str>,
    cx: &App,
    on_select: impl Fn(Option<String>, &mut Window, &mut App) + Clone + 'static,
) -> Option<AnyElement> {
    if harnesses.is_empty() {
        return None;
    }

    let theme = cx.theme();
    let total_prompts: u64 = harnesses
        .iter()
        .map(|h| h.prompt_count)
        .fold(0, u64::saturating_add);
    let total_sessions: u64 = harnesses
        .iter()
        .map(|h| h.session_count)
        .fold(0, u64::saturating_add);
    let mut list = div().flex().flex_col().gap(px(8.0));

    for (idx, row) in harnesses.iter().enumerate() {
        let share = if total_prompts > 0 {
            row.prompt_count as f64 / total_prompts as f64
        } else if total_sessions > 0 {
            row.session_count as f64 / total_sessions as f64
        } else {
            0.0
        };

        let share_pct = (share * 100.0).round() as u32;
        let bar_ratio = (share as f32).clamp(0.02, 1.0);
        let is_selected = selected_filter == Some(row.filter_key.as_str());
        let next_filter = (!is_selected).then(|| row.filter_key.clone());
        let on_click_cb = on_select.clone();
        let subtitle = row
            .top_model
            .clone()
            .unwrap_or_else(|| row.provider_type.as_str().to_string());

        list = list.child(
            ProviderShareCard::new(
                ("chat-recap-harness-card", idx),
                ProviderLogo::from_icon_key(&row.icon_key),
                row.name.clone(),
                subtitle,
                share_pct,
                bar_ratio,
            )
            .selected(is_selected)
            .meta_item(tr!(
                cx,
                "chat_recap.harness_prompts_meta",
                prompts = format_integer_grouped(row.prompt_count)
            ))
            .meta_item(tr!(
                cx,
                "chat_recap.harness_tools_meta",
                tools = format_integer_grouped(row.tool_call_count)
            ))
            .meta_item(tr!(
                cx,
                "chat_recap.harness_sessions_meta",
                sessions = format_integer_grouped(row.session_count)
            ))
            .on_click(move |_event, window, cx| {
                on_click_cb(next_filter.clone(), window, cx);
            }),
        );
    }

    Some(
        Card::new()
            .hairline()
            .fill_height()
            .padding(14.0)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .child(analytics_card_header(
                        tr!(cx, "chat_recap.harnesses_title"),
                        tr!(cx, "chat_recap.harnesses_desc"),
                        None,
                        px(10.0),
                        theme,
                    ))
                    .child(list),
            )
            .into_any_element(),
    )
}

pub(super) fn render_tool_breakdown_card(
    summary: &RecapCoreSummary,
    tool_types: &[RecapToolTypeRow],
    top_tools: &[RecapToolNameRow],
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let total_calls = summary.tool_call_count.max(1);

    let success_badge = summary.tool_success_rate().map(|rate| {
        let pct = (rate * 100.0).round() as u32;

        mono_pill(
            tr!(cx, "chat_recap.tool_success_badge", pct = pct),
            theme.ok,
            theme,
        )
        .into_any_element()
    });

    let rows = tool_types
        .iter()
        .take(6)
        .map(|row| {
            let share = row.call_count as f64 / total_calls as f64;
            let pct = (share * 100.0).round() as u32;
            let ratio = (share as f32).clamp(0.02, 1.0);

            RankedBarRow::new(
                tool_type_label(row.tool_type, cx),
                format_integer_grouped(row.call_count),
                ratio,
                theme.ok.opacity(0.80),
            )
            .value_secondary(format!("({pct}%)"))
        })
        .collect();

    let footer = (!top_tools.is_empty()).then(|| {
        let mut pills = div().flex().flex_wrap().gap(px(6.0));

        for tool in top_tools.iter().take(6) {
            pills = pills.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .px(px(7.0))
                    .py(px(3.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_panel)
                    .font_family(theme.mono_font_family.clone())
                    .text_size(px(10.5))
                    .child(
                        div()
                            .max_w(px(128.0))
                            .truncate()
                            .text_color(theme.fg_primary)
                            .child(tool.tool_name.clone()),
                    )
                    .child(
                        div()
                            .text_color(theme.fg_muted)
                            .child(format_compact_tokens(tool.call_count)),
                    ),
            );
        }

        div()
            .pt(px(8.0))
            .border_t_1()
            .border_color(theme.border_subtle)
            .child(
                div()
                    .mb(px(6.0))
                    .text_size(px(10.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "chat_recap.top_tools_label")),
            )
            .child(pills)
            .into_any_element()
    });

    RankedBreakdownCard::new(
        tr!(cx, "chat_recap.tools_title"),
        tr!(
            cx,
            "chat_recap.tools_desc",
            subagents = summary.subagent_count,
            bg_tasks = summary.background_task_count
        ),
        rows,
        tr!(cx, "chat_recap.tools_empty"),
    )
    .trailing(success_badge)
    .footer(footer)
    .row_gap(px(8.0))
    .fill_height(true)
    .into_any_element()
}

pub(super) fn render_workspace_breakdown_card(
    workspaces: &[RecapWorkspaceRow],
    selected_workspace: Option<&WorkspaceId>,
    cx: &App,
    on_select: impl Fn(Option<WorkspaceId>, &mut Window, &mut App) + Clone + 'static,
) -> AnyElement {
    let theme = cx.theme();

    let total_prompts: u64 = workspaces
        .iter()
        .map(|w| w.prompt_count)
        .fold(0, u64::saturating_add)
        .max(1);

    let rows = workspaces
        .iter()
        .take(6)
        .enumerate()
        .map(|(idx, ws)| {
            let share = ws.prompt_count as f64 / total_prompts as f64;
            let ratio = (share as f32).clamp(0.02, 1.0);
            let is_selected = selected_workspace == Some(&ws.workspace_id);
            let next = (!is_selected).then(|| ws.workspace_id.clone());
            let cb = on_select.clone();

            let diff_right = (ws.diff_added_lines > 0 || ws.diff_deleted_lines > 0).then(|| {
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_color(theme.ok)
                            .child(format!("+{}", format_compact_tokens(ws.diff_added_lines))),
                    )
                    .child(
                        div()
                            .text_color(theme.danger)
                            .child(format!("-{}", format_compact_tokens(ws.diff_deleted_lines))),
                    )
            });

            RankedBarRow::new(
                ws.name.clone(),
                tr!(
                    cx,
                    "chat_recap.harness_prompts_meta",
                    prompts = format_integer_grouped(ws.prompt_count)
                ),
                ratio,
                theme.accent.opacity(0.85),
            )
            .leading_icon(IconName::Folder)
            .bar_height(px(4.5))
            .meta(
                tr!(
                    cx,
                    "chat_recap.workspace_meta",
                    sessions = ws.session_count,
                    tools = format_compact_tokens(ws.tool_call_count)
                ),
                diff_right,
                true,
            )
            .interactive(
                ("chat-recap-workspace-row", idx),
                is_selected,
                move |_event, window, cx| cb(next.clone(), window, cx),
            )
        })
        .collect();

    RankedBreakdownCard::new(
        tr!(cx, "chat_recap.workspaces_title"),
        tr!(cx, "chat_recap.workspaces_desc"),
        rows,
        tr!(cx, "chat_recap.workspaces_empty"),
    )
    .row_gap(px(9.0))
    .fill_height(true)
    .into_any_element()
}

pub(super) fn render_model_breakdown_card(models: &[RecapModelRow], cx: &App) -> AnyElement {
    let theme = cx.theme();

    let total_prompts: u64 = models
        .iter()
        .map(|m| m.prompt_count)
        .fold(0, u64::saturating_add)
        .max(1);

    let rows = models
        .iter()
        .take(6)
        .map(|row| {
            let share = row.prompt_count as f64 / total_prompts as f64;
            let pct = (share * 100.0).round() as u32;
            let ratio = (share as f32).clamp(0.02, 1.0);

            RankedBarRow::new(
                row.model_id.clone(),
                format!("{pct}%"),
                ratio,
                theme.accent.opacity(0.75),
            )
            .meta(
                tr!(
                    cx,
                    "chat_recap.model_prompts_sessions",
                    prompts = format_integer_grouped(row.prompt_count),
                    sessions = row.session_count
                ),
                Some(tr!(
                    cx,
                    "chat_recap.model_output_chars",
                    chars = format_compact_tokens(row.output_chars)
                )),
                true,
            )
        })
        .collect();

    RankedBreakdownCard::new(
        tr!(cx, "chat_recap.models_title"),
        tr!(cx, "chat_recap.models_desc"),
        rows,
        tr!(cx, "chat_recap.models_empty"),
    )
    .fill_height(true)
    .into_any_element()
}

pub(super) fn render_top_sessions_card(
    sessions: &[RecapSessionRow],
    expanded: bool,
    cx: &App,
    on_open_session: impl Fn(RecapSessionRow, &mut Window, &mut App) + Clone + 'static,
    on_toggle_expand: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let theme = cx.theme();

    let visible_count = if expanded {
        sessions.len()
    } else {
        sessions.len().min(INITIAL_VISIBLE_SESSIONS)
    };

    let visible = &sessions[..visible_count];
    let last_idx = visible.len().saturating_sub(1);

    let rows = visible
        .iter()
        .enumerate()
        .map(|(idx, session)| {
            let logo = ProviderLogo::from_icon_key(&session.harness_icon_key);
            let title = display_chat_title(&session.title, cx);
            let row_clone = session.clone();
            let open_cb = on_open_session.clone();
            let hover_bg = theme.bg_control_hover;

            let diff_tip = if session.diff_added_lines > 0 || session.diff_deleted_lines > 0 {
                format!(
                    "{} · +{} / -{}",
                    session.workspace_name, session.diff_added_lines, session.diff_deleted_lines
                )
            } else {
                session.workspace_name.clone()
            };

            let mut row = div()
                .id(("chat-recap-session-row", idx))
                .flex()
                .items_center()
                .gap(px(8.0))
                .px(px(4.0))
                .py(px(7.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .hover(move |style| style.bg(hover_bg))
                .tooltip(tooltip_text(diff_tip))
                .on_click(move |_event, window, cx| {
                    open_cb(row_clone.clone(), window, cx);
                })
                .text_size(px(11.5))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_color(theme.fg_primary)
                                .font_weight(FontWeight::MEDIUM)
                                .truncate()
                                .child(title),
                        )
                        .child(
                            div()
                                .text_size(px(10.0))
                                .text_color(theme.fg_muted)
                                .truncate()
                                .child(session.workspace_name.clone()),
                        ),
                )
                .child(
                    div()
                        .w(px(112.0))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(5.0))
                        .min_w_0()
                        .child(ProviderIcon::new(logo).size(px(12.5)).color(theme.fg_muted))
                        .child(
                            div()
                                .truncate()
                                .text_size(px(11.0))
                                .text_color(theme.fg_muted)
                                .child(session.harness_name.clone()),
                        ),
                )
                .child(mono_table_cell(
                    px(58.0),
                    format_integer_grouped(session.prompt_count),
                    theme.fg_primary,
                    theme,
                ))
                .child(mono_table_cell(
                    px(52.0),
                    format_integer_grouped(session.tool_call_count),
                    theme.fg_muted,
                    theme,
                ))
                .child(mono_table_cell(
                    px(64.0),
                    format_compact_tokens(session.output_chars),
                    theme.fg_muted,
                    theme,
                ));

            if idx < last_idx {
                row = row
                    .border_b_1()
                    .border_color(theme.border_subtle.opacity(0.55));
            }

            row.into_any_element()
        })
        .collect();

    let columns = vec![
        TableColumn::flex(tr!(cx, "chat_recap.session_col_title")),
        TableColumn::fixed(tr!(cx, "chat_recap.session_col_harness"), px(112.0)),
        TableColumn::numeric(tr!(cx, "chat_recap.session_col_prompts"), px(58.0)),
        TableColumn::numeric(tr!(cx, "chat_recap.session_col_tools"), px(52.0)),
        TableColumn::numeric(tr!(cx, "chat_recap.session_col_output"), px(64.0)),
    ];

    let badge = mono_pill(
        tr!(
            cx,
            "chat_recap.sessions_count_badge",
            count = sessions.len()
        ),
        theme.fg_muted,
        theme,
    )
    .into_any_element();

    AnalyticsTableCard::new(
        tr!(cx, "chat_recap.sessions_title"),
        tr!(cx, "chat_recap.sessions_desc"),
        columns,
        rows,
        tr!(cx, "chat_recap.sessions_empty"),
    )
    .trailing(Some(badge))
    .expand_toggle(
        "chat-recap-sessions-expand",
        sessions.len(),
        INITIAL_VISIBLE_SESSIONS,
        expanded,
        on_toggle_expand,
    )
    .into_any_element()
}
