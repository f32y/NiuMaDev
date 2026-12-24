//! KPI cards and breakdown sections (Harnesses, Tool Types, Workspaces, Models, Top Sessions).

use gpui::{
    AnyElement, App, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px, relative,
};
use nmd_base::format::{format_compact_tokens, format_integer_grouped};
use nmd_base::id::WorkspaceId;
use nmd_chat_ui::{ProviderIcon, ProviderLogo};
use nmd_i18n::tr;
use nmd_protocol::chat_recap::{
    RecapCoreSummary, RecapHarnessRow, RecapModelRow, RecapSessionRow, RecapToolNameRow,
    RecapToolTypeRow, RecapWorkspaceRow,
};
use nmd_ui::{ActiveTheme, Card, Icon, IconName, Theme, tooltip_text};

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

pub(super) fn render_kpi_card(props: KpiCardProps, theme: &Theme) -> AnyElement {
    let mut top_row = div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .min_w_0()
        .child(
            div()
                .font_family(theme.mono_font_family.clone())
                .text_size(px(15.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_primary)
                .truncate()
                .child(props.value),
        );

    if let Some((delta_text, pct)) = props.delta {
        let (bg, fg) = if pct > 0 {
            (theme.ok.opacity(0.14), theme.ok)
        } else if pct < 0 {
            (theme.warn.opacity(0.14), theme.warn)
        } else {
            (theme.bg_control, theme.fg_muted)
        };

        top_row = top_row.child(
            div()
                .flex_shrink_0()
                .px(px(5.0))
                .py(px(1.0))
                .rounded(px(4.0))
                .bg(bg)
                .font_family(theme.mono_font_family.clone())
                .text_size(px(10.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .child(delta_text),
        );
    }

    let mut label_row = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x(px(6.0))
        .gap_y(px(2.0))
        .mt(px(2.0))
        .text_size(px(11.0))
        .text_color(theme.fg_muted)
        .child(div().whitespace_nowrap().child(props.label));

    if let Some(hint) = props.hint {
        label_row = label_row.child(
            div()
                .flex_shrink_0()
                .px(px(5.0))
                .py(px(1.0))
                .rounded(px(4.0))
                .bg(theme.bg_control)
                .font_family(theme.mono_font_family.clone())
                .text_size(px(9.5))
                .text_color(theme.fg_primary)
                .whitespace_nowrap()
                .child(hint),
        );
    }

    let debug_key = props.debug_key;

    Card::new()
        .hairline()
        .fill_height()
        .padding(11.0)
        .debug_selector(move || format!("chat-recap-kpi:{debug_key}"))
        .child(
            div()
                .flex()
                .flex_1()
                .items_center()
                .gap(px(9.0))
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
                        .child(Icon::new(props.icon).size(px(14.5)).color(theme.fg_muted)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(top_row)
                        .child(label_row),
                ),
        )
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
        let logo = ProviderLogo::from_icon_key(&row.icon_key);

        let next_filter = if is_selected {
            None
        } else {
            Some(row.filter_key.clone())
        };

        let on_click_cb = on_select.clone();
        let hover_bg = theme.bg_control_hover;
        let hover_border = theme.border_strong;

        let subtitle = row
            .top_model
            .clone()
            .unwrap_or_else(|| row.provider_type.as_str().to_string());

        let border_color = if is_selected {
            theme.accent
        } else {
            theme.border_subtle
        };

        list = list.child(
            div()
                .id(("chat-recap-harness-card", idx))
                .flex()
                .flex_col()
                .p(px(11.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(border_color)
                .bg(if is_selected {
                    theme.accent.opacity(0.08)
                } else {
                    theme.bg_frame.opacity(0.55)
                })
                .cursor_pointer()
                .hover(move |style| style.bg(hover_bg).border_color(hover_border))
                .on_click(move |_event, window, cx| {
                    on_click_cb(next_filter.clone(), window, cx);
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .min_w_0()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .size(px(26.0))
                                        .flex_shrink_0()
                                        .rounded(px(7.0))
                                        .border_1()
                                        .border_color(theme.border_subtle)
                                        .bg(theme.bg_panel)
                                        .child(
                                            ProviderIcon::new(logo)
                                                .size(px(13.5))
                                                .color(theme.fg_primary),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_size(px(12.0))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(theme.fg_primary)
                                                .truncate()
                                                .child(row.name.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(10.5))
                                                .text_color(theme.fg_muted)
                                                .truncate()
                                                .child(subtitle),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(5.0))
                                .bg(theme.bg_control)
                                .font_family(theme.mono_font_family.clone())
                                .text_size(px(10.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.fg_primary)
                                .child(format!("{share_pct}%")),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .mt(px(8.0))
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(10.5))
                        .text_color(theme.fg_muted)
                        .child(tr!(
                            cx,
                            "chat_recap.harness_prompts_meta",
                            prompts = format_integer_grouped(row.prompt_count)
                        ))
                        .child(tr!(
                            cx,
                            "chat_recap.harness_tools_meta",
                            tools = format_integer_grouped(row.tool_call_count)
                        ))
                        .child(tr!(
                            cx,
                            "chat_recap.harness_sessions_meta",
                            sessions = format_integer_grouped(row.session_count)
                        )),
                )
                .child(
                    div()
                        .mt(px(6.0))
                        .h(px(5.0))
                        .w_full()
                        .rounded_full()
                        .overflow_hidden()
                        .bg(theme.bg_control)
                        .child(
                            div()
                                .h_full()
                                .w(relative(bar_ratio))
                                .rounded_full()
                                .bg(theme.accent),
                        ),
                ),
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
                    .child(
                        div()
                            .mb(px(10.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.fg_primary)
                                    .child(tr!(cx, "chat_recap.harnesses_title")),
                            )
                            .child(
                                div()
                                    .mt(px(2.0))
                                    .text_size(px(11.0))
                                    .text_color(theme.fg_muted)
                                    .child(tr!(cx, "chat_recap.harnesses_desc")),
                            ),
                    )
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

        tr!(cx, "chat_recap.tool_success_badge", pct = pct)
    });

    let mut header = div()
        .flex()
        .items_start()
        .justify_between()
        .gap(px(8.0))
        .mb(px(10.0))
        .child(
            div()
                .flex()
                .flex_col()
                .min_w_0()
                .child(
                    div()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.fg_primary)
                        .child(tr!(cx, "chat_recap.tools_title")),
                )
                .child(
                    div()
                        .mt(px(2.0))
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(tr!(
                            cx,
                            "chat_recap.tools_desc",
                            subagents = summary.subagent_count,
                            bg_tasks = summary.background_task_count
                        )),
                ),
        );

    if let Some(badge) = success_badge {
        header = header.child(
            div()
                .flex_shrink_0()
                .px(px(7.0))
                .py(px(2.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_panel)
                .font_family(theme.mono_font_family.clone())
                .text_size(px(10.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.ok)
                .child(badge),
        );
    }

    let body: AnyElement = if tool_types.is_empty() {
        div()
            .py(px(12.0))
            .text_size(px(11.5))
            .text_color(theme.fg_muted)
            .child(tr!(cx, "chat_recap.tools_empty"))
            .into_any_element()
    } else {
        let mut type_rows = div().flex().flex_col().gap(px(8.0));

        for row in tool_types.iter().take(6) {
            let share = row.call_count as f64 / total_calls as f64;
            let pct = (share * 100.0).round() as u32;
            let ratio = (share as f32).clamp(0.02, 1.0);

            type_rows = type_rows.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .text_size(px(11.5))
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.fg_primary)
                                    .child(tool_type_label(row.tool_type, cx)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_baseline()
                                    .gap(px(4.0))
                                    .font_family(theme.mono_font_family.clone())
                                    .child(
                                        div()
                                            .text_color(theme.fg_primary)
                                            .child(format_integer_grouped(row.call_count)),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(theme.fg_muted)
                                            .child(format!("({pct}%)")),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .h(px(5.0))
                            .w_full()
                            .rounded_full()
                            .overflow_hidden()
                            .bg(theme.bg_control)
                            .child(
                                div()
                                    .h_full()
                                    .w(relative(ratio))
                                    .rounded_full()
                                    .bg(theme.ok.opacity(0.80)),
                            ),
                    ),
            );
        }

        let mut container = div().flex().flex_col().gap(px(10.0)).child(type_rows);

        if !top_tools.is_empty() {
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

            container = container.child(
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
                    .child(pills),
            );
        }

        container.into_any_element()
    };

    Card::new()
        .hairline()
        .fill_height()
        .padding(14.0)
        .child(div().flex().flex_col().w_full().child(header).child(body))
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

    let body: AnyElement =
        if workspaces.is_empty() {
            div()
                .py(px(10.0))
                .text_size(px(11.5))
                .text_color(theme.fg_muted)
                .child(tr!(cx, "chat_recap.workspaces_empty"))
                .into_any_element()
        } else {
            let mut list = div().flex().flex_col().gap(px(9.0));

            for (idx, ws) in workspaces.iter().take(6).enumerate() {
                let share = ws.prompt_count as f64 / total_prompts as f64;
                let ratio = (share as f32).clamp(0.02, 1.0);
                let is_selected = selected_workspace == Some(&ws.workspace_id);
                let next = (!is_selected).then(|| ws.workspace_id.clone());
                let cb = on_select.clone();
                let hover_bg = theme.bg_control_hover;

                let mut meta_row = div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .font_family(theme.mono_font_family.clone())
                    .text_size(px(10.5))
                    .text_color(theme.fg_muted)
                    .child(tr!(
                        cx,
                        "chat_recap.workspace_meta",
                        sessions = ws.session_count,
                        tools = format_compact_tokens(ws.tool_call_count)
                    ));

                if ws.diff_added_lines > 0 || ws.diff_deleted_lines > 0 {
                    meta_row =
                        meta_row.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .child(div().text_color(theme.ok).child(format!(
                                    "+{}",
                                    format_compact_tokens(ws.diff_added_lines)
                                )))
                                .child(div().text_color(theme.danger).child(format!(
                                    "-{}",
                                    format_compact_tokens(ws.diff_deleted_lines)
                                ))),
                        );
                }

                list = list.child(
                    div()
                        .id(("chat-recap-workspace-row", idx))
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .p(px(7.0))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(if is_selected {
                            theme.accent
                        } else {
                            theme.border_subtle.opacity(0.6)
                        })
                        .bg(if is_selected {
                            theme.accent.opacity(0.08)
                        } else {
                            theme.bg_panel.opacity(0.45)
                        })
                        .cursor_pointer()
                        .hover(move |style| style.bg(hover_bg))
                        .on_click(move |_event, window, cx| {
                            cb(next.clone(), window, cx);
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .text_size(px(11.5))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(5.0))
                                        .min_w_0()
                                        .child(
                                            Icon::new(IconName::Folder)
                                                .size(px(12.5))
                                                .color(theme.fg_muted),
                                        )
                                        .child(
                                            div()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(theme.fg_primary)
                                                .truncate()
                                                .child(ws.name.clone()),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .font_family(theme.mono_font_family.clone())
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.fg_primary)
                                        .child(tr!(
                                            cx,
                                            "chat_recap.harness_prompts_meta",
                                            prompts = format_integer_grouped(ws.prompt_count)
                                        )),
                                ),
                        )
                        .child(
                            div()
                                .h(px(4.5))
                                .w_full()
                                .rounded_full()
                                .overflow_hidden()
                                .bg(theme.bg_control)
                                .child(
                                    div()
                                        .h_full()
                                        .w(relative(ratio))
                                        .rounded_full()
                                        .bg(theme.accent.opacity(0.85)),
                                ),
                        )
                        .child(meta_row),
                );
            }

            list.into_any_element()
        };

    Card::new()
        .hairline()
        .fill_height()
        .padding(14.0)
        .child(
            div()
                .flex()
                .flex_col()
                .w_full()
                .child(
                    div()
                        .mb(px(10.0))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.fg_primary)
                                .child(tr!(cx, "chat_recap.workspaces_title")),
                        )
                        .child(
                            div()
                                .mt(px(2.0))
                                .text_size(px(11.0))
                                .text_color(theme.fg_muted)
                                .child(tr!(cx, "chat_recap.workspaces_desc")),
                        ),
                )
                .child(body),
        )
        .into_any_element()
}

pub(super) fn render_model_breakdown_card(models: &[RecapModelRow], cx: &App) -> AnyElement {
    let theme = cx.theme();

    let total_prompts: u64 = models
        .iter()
        .map(|m| m.prompt_count)
        .fold(0, u64::saturating_add)
        .max(1);

    let body: AnyElement = if models.is_empty() {
        div()
            .py(px(10.0))
            .text_size(px(11.5))
            .text_color(theme.fg_muted)
            .child(tr!(cx, "chat_recap.models_empty"))
            .into_any_element()
    } else {
        let mut list = div().flex().flex_col().gap(px(10.0));

        for row in models.iter().take(6) {
            let share = row.prompt_count as f64 / total_prompts as f64;
            let pct = (share * 100.0).round() as u32;
            let ratio = (share as f32).clamp(0.02, 1.0);

            list = list.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .justify_between()
                            .gap(px(8.0))
                            .text_size(px(11.5))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.fg_primary)
                                    .child(row.model_id.clone()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_color(theme.fg_primary)
                                    .child(format!("{pct}%")),
                            ),
                    )
                    .child(
                        div()
                            .h(px(5.0))
                            .w_full()
                            .rounded_full()
                            .overflow_hidden()
                            .bg(theme.bg_control)
                            .child(
                                div()
                                    .h_full()
                                    .w(relative(ratio))
                                    .rounded_full()
                                    .bg(theme.accent.opacity(0.75)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(10.5))
                            .text_color(theme.fg_muted)
                            .child(tr!(
                                cx,
                                "chat_recap.model_prompts_sessions",
                                prompts = format_integer_grouped(row.prompt_count),
                                sessions = row.session_count
                            ))
                            .child(tr!(
                                cx,
                                "chat_recap.model_output_chars",
                                chars = format_compact_tokens(row.output_chars)
                            )),
                    ),
            );
        }

        list.into_any_element()
    };

    Card::new()
        .hairline()
        .fill_height()
        .padding(14.0)
        .child(
            div()
                .flex()
                .flex_col()
                .w_full()
                .child(
                    div()
                        .mb(px(10.0))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.fg_primary)
                                .child(tr!(cx, "chat_recap.models_title")),
                        )
                        .child(
                            div()
                                .mt(px(2.0))
                                .text_size(px(11.0))
                                .text_color(theme.fg_muted)
                                .child(tr!(cx, "chat_recap.models_desc")),
                        ),
                )
                .child(body),
        )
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
    let has_more = sessions.len() > INITIAL_VISIBLE_SESSIONS;

    let body: AnyElement = if visible.is_empty() {
        div()
            .py(px(10.0))
            .text_size(px(11.5))
            .text_color(theme.fg_muted)
            .child(tr!(cx, "chat_recap.sessions_empty"))
            .into_any_element()
    } else {
        let mut table = div().flex().flex_col().w_full();

        table = table.child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .py(px(6.0))
                .border_b_1()
                .border_color(theme.border_subtle)
                .text_size(px(10.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_muted)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(tr!(cx, "chat_recap.session_col_title")),
                )
                .child(
                    div()
                        .w(px(112.0))
                        .flex_shrink_0()
                        .child(tr!(cx, "chat_recap.session_col_harness")),
                )
                .child(
                    div()
                        .w(px(58.0))
                        .flex_shrink_0()
                        .flex()
                        .justify_end()
                        .child(tr!(cx, "chat_recap.session_col_prompts")),
                )
                .child(
                    div()
                        .w(px(52.0))
                        .flex_shrink_0()
                        .flex()
                        .justify_end()
                        .child(tr!(cx, "chat_recap.session_col_tools")),
                )
                .child(
                    div()
                        .w(px(64.0))
                        .flex_shrink_0()
                        .flex()
                        .justify_end()
                        .child(tr!(cx, "chat_recap.session_col_output")),
                ),
        );

        let last_idx = visible.len().saturating_sub(1);

        for (idx, session) in visible.iter().enumerate() {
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
                .child(
                    div()
                        .w(px(58.0))
                        .flex_shrink_0()
                        .flex()
                        .justify_end()
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(11.0))
                        .text_color(theme.fg_primary)
                        .child(format_integer_grouped(session.prompt_count)),
                )
                .child(
                    div()
                        .w(px(52.0))
                        .flex_shrink_0()
                        .flex()
                        .justify_end()
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(format_integer_grouped(session.tool_call_count)),
                )
                .child(
                    div()
                        .w(px(64.0))
                        .flex_shrink_0()
                        .flex()
                        .justify_end()
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(format_compact_tokens(session.output_chars)),
                );

            if idx < last_idx {
                row = row
                    .border_b_1()
                    .border_color(theme.border_subtle.opacity(0.55));
            }

            table = table.child(row);
        }

        if has_more {
            let label = if expanded {
                format!("{INITIAL_VISIBLE_SESSIONS} / {}", sessions.len())
            } else {
                format!("+{}", sessions.len() - INITIAL_VISIBLE_SESSIONS)
            };

            let hover_border = theme.border_strong;
            let fg_primary = theme.fg_primary;

            table = table.child(
                div().flex().justify_center().mt(px(8.0)).child(
                    div()
                        .id("chat-recap-sessions-expand")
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
                        .child(label),
                ),
            );
        }

        table.into_any_element()
    };

    Card::new()
        .hairline()
        .padding(14.0)
        .child(
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .mb(px(10.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.fg_primary)
                                        .child(tr!(cx, "chat_recap.sessions_title")),
                                )
                                .child(
                                    div()
                                        .mt(px(2.0))
                                        .text_size(px(11.0))
                                        .text_color(theme.fg_muted)
                                        .child(tr!(cx, "chat_recap.sessions_desc")),
                                ),
                        )
                        .child(
                            div()
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(6.0))
                                .border_1()
                                .border_color(theme.border_subtle)
                                .bg(theme.bg_panel)
                                .font_family(theme.mono_font_family.clone())
                                .text_size(px(10.0))
                                .text_color(theme.fg_muted)
                                .child(tr!(
                                    cx,
                                    "chat_recap.sessions_count_badge",
                                    count = sessions.len()
                                )),
                        ),
                )
                .child(body),
        )
        .into_any_element()
}
