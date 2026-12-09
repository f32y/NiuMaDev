//! Inline subagent run cards and collapsible multi-subagent group cards.

use std::collections::HashSet;
use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Pixels, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use nmd_protocol::chat::{SubagentStatus, SubagentSummary};
use nmd_protocol::id::SubagentId;
use nmd_ui::{
    ActiveTheme, AgentStatusIcon, AgentVisualStatus, AnimatedDisclosureSet, CollapsibleReveal,
    Icon, IconName, ShimmerText, SurfaceRim, Theme, render_rotating_chevron,
    resolve_agent_visual_status, tooltip_text, tr,
};

use crate::grouper::{SubagentEntry, SubagentGroupRow, format_elapsed_duration};
use crate::markdown::{MarkdownPendingRequests, MarkdownRenderContext, render_markdown_blocks};

const MAX_PREVIEW_HEIGHT_PX: f32 = 220.0;
const MIN_SETTLED_DURATION_MS: u64 = 100;

pub type SubagentToggleHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

pub type SubagentActionHandler = Rc<dyn Fn(SubagentId, &mut Window, &mut App)>;

pub type SubagentTextHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

pub struct SubagentCardRenderContext<'a> {
    pub now_ms: u64,
    pub workspace_root: Option<&'a str>,
    pub attention_subagents: &'a HashSet<SubagentId>,
    pub expanded_groups: &'a AnimatedDisclosureSet,
    pub expanded_cards: &'a AnimatedDisclosureSet,
    pub expanded_code_blocks: &'a HashSet<SharedString>,
    pub mermaid_code_blocks: &'a HashSet<SharedString>,
    pub on_toggle_group: Option<SubagentToggleHandler>,
    pub on_toggle_card: Option<SubagentToggleHandler>,
    pub on_open_subagent: Option<SubagentActionHandler>,
    pub on_stop_subagent: Option<SubagentActionHandler>,
    pub on_copy_code: Option<SubagentTextHandler>,
    pub on_toggle_code_expand: Option<SubagentToggleHandler>,
    pub on_toggle_mermaid_code: Option<SubagentToggleHandler>,
    pub on_open_url: Option<SubagentTextHandler>,
}

/// Formats token counts in compact notation (`850`, `1.2k`, `150k`, `1.5M`).
pub fn format_compact_tokens(tokens: u64) -> String {
    if tokens < 1_000 {
        format!("{tokens}")
    } else if tokens < 100_000 {
        let tenths = (tokens + 50) / 100;

        if tenths.is_multiple_of(10) {
            format!("{}k", tenths / 10)
        } else {
            format!("{}.{}k", tenths / 10, tenths % 10)
        }
    } else if tokens < 1_000_000 {
        format!("{}k", (tokens + 500) / 1_000)
    } else {
        let tenths = (tokens + 50_000) / 100_000;

        if tenths.is_multiple_of(10) {
            format!("{}M", tenths / 10)
        } else {
            format!("{}.{}M", tenths / 10, tenths % 10)
        }
    }
}

/// Formats a subagent's live or settled elapsed duration, hiding settled durations under 100ms.
pub fn format_subagent_elapsed(summary: &SubagentSummary, now_ms: u64) -> Option<SharedString> {
    if summary.started_at_ms == 0 {
        return None;
    }

    let started_ms = summary.started_at_ms;

    if summary.status.is_active() {
        return Some(format_elapsed_duration(now_ms.saturating_sub(started_ms)));
    }

    let settled_ms = summary.settled_at_ms.filter(|&ts| ts >= started_ms)?;
    let duration_ms = settled_ms.saturating_sub(started_ms);

    (duration_ms >= MIN_SETTLED_DURATION_MS).then(|| format_elapsed_duration(duration_ms))
}

/// Returns the unified Onyx status icon element for a subagent lifecycle status
/// (2x2 clockwise dot chase while active, blinking `>_` for background-only work,
/// pulsing shield when awaiting user attention).
pub fn subagent_status_icon_for(
    id: impl Into<gpui::ElementId>,
    status: SubagentStatus,
    needs_attention: bool,
    is_background_task: bool,
    size: Pixels,
    theme: &Theme,
) -> AnyElement {
    let pending_icon = needs_attention.then_some(IconName::Shield);

    let fallback = match status {
        SubagentStatus::Completed => AgentVisualStatus::Completed,
        SubagentStatus::Failed => AgentVisualStatus::Failed,
        SubagentStatus::Stopped => AgentVisualStatus::Stopped,
        SubagentStatus::Idle | SubagentStatus::Unknown => AgentVisualStatus::Idle {
            icon: Some(IconName::Bot),
        },
        SubagentStatus::Pending | SubagentStatus::Running => AgentVisualStatus::Loading,
    };

    let resolved = resolve_agent_visual_status(
        pending_icon,
        status.is_active() && is_background_task,
        status.is_active(),
        false,
        fallback,
    );

    let mut el = AgentStatusIcon::new(id, resolved).size(size);

    if matches!(
        resolved,
        AgentVisualStatus::Loading | AgentVisualStatus::BackgroundWorking
    ) {
        el = el.color(theme.accent);
    }

    el.into_any_element()
}

/// Returns the status icon element for a subagent lifecycle status.
pub fn subagent_status_icon(status: SubagentStatus, size: Pixels, theme: &Theme) -> AnyElement {
    subagent_status_icon_for("subagent-status-icon", status, false, false, size, theme)
}

/// Returns the localized status label for a subagent status.
pub fn subagent_status_label(status: SubagentStatus, cx: &App) -> SharedString {
    match status {
        SubagentStatus::Pending => tr!(cx, "subagent.status_pending"),
        SubagentStatus::Running => tr!(cx, "subagent.status_running"),
        SubagentStatus::Idle => tr!(cx, "subagent.status_idle"),
        SubagentStatus::Completed => tr!(cx, "subagent.status_completed"),
        SubagentStatus::Failed => tr!(cx, "subagent.status_failed"),
        SubagentStatus::Stopped => tr!(cx, "subagent.status_stopped"),
        SubagentStatus::Unknown => tr!(cx, "subagent.status_unknown"),
    }
}

/// Returns the semantic foreground and soft background tint for a subagent status badge.
pub fn subagent_status_colors(status: SubagentStatus, theme: &Theme) -> (Hsla, Hsla) {
    match status {
        SubagentStatus::Pending | SubagentStatus::Running => (theme.accent, theme.accent_soft),
        SubagentStatus::Completed => (theme.ok, theme.ok_soft),
        SubagentStatus::Failed => (theme.danger, theme.danger_soft),
        SubagentStatus::Stopped | SubagentStatus::Idle | SubagentStatus::Unknown => {
            (theme.fg_muted, theme.bg_control)
        }
    }
}

/// Renders either a standalone subagent run card or a collapsible multi-subagent group card.
pub fn render_subagent_group_row(
    row: &SubagentGroupRow,
    ctx: &SubagentCardRenderContext<'_>,
    pending_md: &mut MarkdownPendingRequests<'_>,
    cx: &App,
) -> AnyElement {
    let Some(first) = row.entries.first() else {
        return div().into_any_element();
    };

    if row.entries.len() == 1 {
        return div()
            .w_full()
            .my(px(6.0))
            .child(render_subagent_run_card(
                &row.key, first, false, ctx, pending_md, cx,
            ))
            .into_any_element();
    }

    render_subagent_group_card(row, ctx, pending_md, cx)
}

fn render_subagent_group_card(
    row: &SubagentGroupRow,
    ctx: &SubagentCardRenderContext<'_>,
    pending_md: &mut MarkdownPendingRequests<'_>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let is_open = ctx.expanded_groups.is_open(&row.key);
    let is_mounted = ctx.expanded_groups.is_mounted(&row.key);
    let initial_open = ctx.expanded_groups.initial_open(&row.key);

    let stats = aggregate_group_stats(&row.entries, ctx.now_ms);

    let any_attention = row
        .entries
        .iter()
        .any(|entry| ctx.attention_subagents.contains(&entry.summary.subagent_id));

    let border_color = if any_attention {
        theme.warn.opacity(0.45)
    } else if stats.running > 0 {
        theme.accent_border
    } else if stats.failed > 0 {
        theme.danger.opacity(0.35)
    } else {
        theme.border_subtle
    };

    let group_title = if stats.running > 0 {
        tr!(cx, "subagent.group_starting", count = row.entries.len())
    } else {
        tr!(cx, "subagent.group_started", count = row.entries.len())
    };

    let hover_bg = theme.bg_control;
    let group_key = row.key.clone();
    let selector_key = row.key.clone();

    let mut left = div()
        .flex()
        .items_center()
        .gap(px(7.0))
        .min_w_0()
        .flex_1()
        .child(render_rotating_chevron(
            SharedString::from(format!("{}-grp-chevron", row.key)),
            is_open,
            px(13.0),
            theme.fg_muted,
        ))
        .child(subagent_status_icon_for(
            SharedString::from(format!("{}-grp-status", row.key)),
            stats.status,
            any_attention,
            false,
            px(13.5),
            theme,
        ))
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .child(group_title),
        );

    if stats.running > 0 {
        left = left.child(render_count_chip(
            tr!(cx, "subagent.count_running", count = stats.running),
            theme.accent,
            theme.accent_soft,
        ));
    }

    if stats.completed > 0 {
        left = left.child(render_count_chip(
            tr!(cx, "subagent.count_completed", count = stats.completed),
            theme.ok,
            theme.ok_soft,
        ));
    }

    if stats.failed > 0 {
        left = left.child(render_count_chip(
            tr!(cx, "subagent.count_failed", count = stats.failed),
            theme.danger,
            theme.danger_soft,
        ));
    }

    if stats.stopped > 0 {
        left = left.child(render_count_chip(
            tr!(cx, "subagent.count_stopped", count = stats.stopped),
            theme.fg_muted,
            theme.bg_control,
        ));
    }

    let mut right = div()
        .flex()
        .items_center()
        .gap(px(8.0))
        .flex_shrink_0()
        .text_size(px(11.5))
        .text_color(theme.fg_muted);

    if let Some(elapsed) = stats.elapsed {
        right = right.child(elapsed);
    }

    if stats.running == 0 && stats.total_tokens > 0 {
        right = right.child(tr!(
            cx,
            "subagent.tokens_compact",
            tokens = format_compact_tokens(stats.total_tokens)
        ));
    }

    let mut header = div()
        .id(SharedString::from(format!("{}-grp-header", row.key)))
        .debug_selector(move || format!("subagent-group-header:{selector_key}"))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .min_h(px(38.0))
        .px(px(12.0))
        .py(px(7.0))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .child(left)
        .child(right);

    if let Some(on_toggle) = ctx.on_toggle_group.as_ref().map(Rc::clone) {
        header = header.on_click(move |_event: &ClickEvent, window, cx| {
            on_toggle(group_key.clone(), window, cx);
        });
    }

    let root_selector = row.key.clone();

    let mut card = div()
        .debug_selector(move || format!("subagent-group-card:{root_selector}"))
        .relative()
        .flex()
        .flex_col()
        .w_full()
        .my(px(6.0))
        .rounded(px(12.0))
        .border_1()
        .border_color(border_color)
        .bg(if any_attention {
            theme.warn_soft.opacity(0.35)
        } else {
            theme.bg_panel
        })
        .shadow(theme.shadow_card.clone())
        .overflow_hidden()
        .child(SurfaceRim::inset_hairline(px(12.0), theme.surface_hairline))
        .child(header);

    if is_mounted {
        let mut children = div().flex().flex_col().w_full();

        for entry in &row.entries {
            children = children.child(
                div()
                    .w_full()
                    .border_t_1()
                    .border_color(theme.border_subtle)
                    .child(render_subagent_run_card(
                        &row.key, entry, true, ctx, pending_md, cx,
                    )),
            );
        }

        card = card.child(
            CollapsibleReveal::new(
                SharedString::from(format!("{}-grp-reveal", row.key)),
                is_open,
                children,
            )
            .initial_open(initial_open),
        );
    }

    card.into_any_element()
}

fn render_subagent_run_card(
    row_key: &SharedString,
    entry: &SubagentEntry,
    nested: bool,
    ctx: &SubagentCardRenderContext<'_>,
    pending_md: &mut MarkdownPendingRequests<'_>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let summary = &entry.summary;
    let card_key = SharedString::from(format!("{row_key}-card-{}", summary.subagent_id.as_str()));
    let is_open = ctx.expanded_cards.is_open(&card_key);
    let is_mounted = ctx.expanded_cards.is_mounted(&card_key);
    let initial_open = ctx.expanded_cards.initial_open(&card_key);
    let is_active = summary.status.is_active();
    let needs_attention = ctx.attention_subagents.contains(&summary.subagent_id);
    let hover_group = SharedString::from(format!("{card_key}-hover-grp"));

    let label: SharedString = if summary.label.trim().is_empty() {
        tr!(cx, "subagent.default_label")
    } else {
        SharedString::from(summary.label.clone())
    };

    let show_agent_type = summary
        .agent_type
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case(label.as_ref()));

    let live_subtitle = if is_active {
        summary
            .current_operation
            .as_ref()
            .map(|op| {
                op.summary
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(op.tool_name.as_str())
                    .to_string()
            })
            .or_else(|| {
                summary
                    .last_message
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
            })
    } else {
        summary
            .error
            .as_deref()
            .or(summary.last_message.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.lines().next().unwrap_or(s).trim().to_string())
    };

    let mut top_row = div()
        .flex()
        .items_center()
        .gap(px(6.0))
        .min_w_0()
        .flex_1()
        .child(render_rotating_chevron(
            SharedString::from(format!("{card_key}-chevron")),
            is_open,
            px(12.5),
            theme.fg_muted,
        ))
        .child(subagent_status_icon_for(
            SharedString::from(format!("{card_key}-status")),
            summary.status,
            needs_attention,
            false,
            px(13.0),
            theme,
        ))
        .child(
            div()
                .flex_shrink_0()
                .max_w(px(260.0))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .child(label),
        );

    if let Some(agent_type) = show_agent_type {
        top_row = top_row.child(render_muted_pill(
            SharedString::from(agent_type.to_string()),
            theme,
        ));
    }

    if is_active && summary.is_background {
        top_row = top_row.child(render_count_chip(
            tr!(cx, "subagent.background_badge"),
            theme.accent,
            theme.accent_soft,
        ));
    }

    let mut left = div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .min_w_0()
        .flex_1()
        .child(top_row);

    if !is_open && let Some(subtitle) = live_subtitle {
        let subtitle_el: AnyElement = if is_active && summary.current_operation.is_some() {
            div()
                .pl(px(36.0))
                .overflow_hidden()
                .child(
                    ShimmerText::new(SharedString::from(format!("{card_key}-live-op")), subtitle)
                        .active(true)
                        .font_size(px(11.5))
                        .colors(theme.fg_muted, theme.fg_primary),
                )
                .into_any_element()
        } else {
            div()
                .pl(px(36.0))
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(11.5))
                .text_color(if summary.status == SubagentStatus::Failed {
                    theme.danger
                } else {
                    theme.fg_muted
                })
                .child(subtitle)
                .into_any_element()
        };

        left = left.child(subtitle_el);
    }

    let mut right = div().flex().items_center().gap(px(6.0)).flex_shrink_0();

    if let Some(elapsed) = format_subagent_elapsed(summary, ctx.now_ms) {
        right = right.child(
            div()
                .text_size(px(11.5))
                .text_color(theme.fg_muted)
                .child(elapsed),
        );
    }

    if !is_active && let Some(tokens) = summary.tokens.filter(|&count| count > 0) {
        right = right.child(
            div()
                .text_size(px(11.5))
                .text_color(theme.fg_muted)
                .child(format_compact_tokens(tokens)),
        );
    }

    if is_active
        && summary.can_stop
        && let Some(on_stop) = ctx.on_stop_subagent.as_ref().map(Rc::clone)
    {
        let subagent_id = summary.subagent_id.clone();
        let selector_id = summary.subagent_id.clone();

        right = right.child(
            div()
                .opacity(0.0)
                .group_hover(hover_group.clone(), |s| s.opacity(1.0))
                .child(render_card_action_button(
                    SharedString::from(format!("{card_key}-stop")),
                    move || format!("subagent-card-stop:{}", selector_id.as_str()),
                    IconName::Square,
                    tr!(cx, "subagent.stop"),
                    theme.danger,
                    theme.danger_soft,
                    move |_event, window, cx| {
                        on_stop(subagent_id.clone(), window, cx);
                    },
                )),
        );
    }

    if summary.has_transcript
        && let Some(on_open) = ctx.on_open_subagent.as_ref().map(Rc::clone)
    {
        let subagent_id = summary.subagent_id.clone();
        let selector_id = summary.subagent_id.clone();

        right = right.child(render_card_action_button(
            SharedString::from(format!("{card_key}-open")),
            move || format!("subagent-card-open:{}", selector_id.as_str()),
            IconName::PanelBottom,
            tr!(cx, "subagent.open_details"),
            theme.accent,
            theme.accent_soft,
            move |_event, window, cx| {
                on_open(subagent_id.clone(), window, cx);
            },
        ));
    }

    let hover_bg = theme.bg_control;
    let toggle_key = card_key.clone();
    let header_selector = summary.subagent_id.clone();

    let mut header = div()
        .id(SharedString::from(format!("{card_key}-header")))
        .debug_selector(move || format!("subagent-card-header:{}", header_selector.as_str()))
        .group(hover_group)
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .min_h(px(36.0))
        .px(px(12.0))
        .py(px(7.0))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .child(left)
        .child(right);

    if let Some(on_toggle) = ctx.on_toggle_card.as_ref().map(Rc::clone) {
        header = header.on_click(move |_event: &ClickEvent, window, cx| {
            on_toggle(toggle_key.clone(), window, cx);
        });
    }

    let card_selector = summary.subagent_id.clone();

    let mut card = div()
        .debug_selector(move || format!("subagent-card:{}", card_selector.as_str()))
        .relative()
        .flex()
        .flex_col()
        .w_full();

    if !nested {
        let border_color = if needs_attention {
            theme.warn.opacity(0.45)
        } else if is_active {
            theme.accent_border
        } else if summary.status == SubagentStatus::Failed {
            theme.danger.opacity(0.35)
        } else {
            theme.border_subtle
        };

        let bg_color = if needs_attention {
            theme.warn_soft.opacity(0.38)
        } else {
            theme.bg_panel
        };

        card = card
            .rounded(px(14.0))
            .border_1()
            .border_color(border_color)
            .bg(bg_color)
            .shadow(theme.shadow_card.clone())
            .overflow_hidden()
            .child(SurfaceRim::inset_hairline(px(14.0), theme.surface_hairline));
    } else if needs_attention {
        card = card.bg(theme.warn_soft.opacity(0.30));
    }

    card = card.child(header);

    if is_mounted {
        let body = render_subagent_preview_body(&card_key, entry, ctx, pending_md, cx);

        card = card.child(
            CollapsibleReveal::new(
                SharedString::from(format!("{card_key}-reveal")),
                is_open,
                body,
            )
            .initial_open(initial_open),
        );
    }

    card.into_any_element()
}

fn render_subagent_preview_body(
    card_key: &SharedString,
    entry: &SubagentEntry,
    ctx: &SubagentCardRenderContext<'_>,
    pending_md: &mut MarkdownPendingRequests<'_>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let summary = &entry.summary;

    let mut body = div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .w_full()
        .px(px(12.0))
        .py(px(10.0))
        .border_t_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_control.opacity(0.35));

    body = body.child(render_metadata_pills(summary, theme, cx));

    let mut has_detail = false;

    if summary.status.is_active()
        && let Some(op) = &summary.current_operation
    {
        has_detail = true;

        let mut text = op.tool_name.clone();

        if let Some(detail) = op
            .summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != op.tool_name)
        {
            text.push_str(": ");
            text.push_str(detail);
        }

        body = body.child(
            div()
                .w_full()
                .px(px(8.0))
                .py(px(6.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_code)
                .font_family(theme.mono_font_family.clone())
                .text_size(px(11.5))
                .line_height(px(16.0))
                .text_color(theme.fg_secondary)
                .child(text),
        );
    }

    if let Some(error) = summary
        .error
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        has_detail = true;

        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .w_full()
                .px(px(10.0))
                .py(px(7.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(theme.danger.opacity(0.35))
                .bg(theme.danger_soft)
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.danger)
                        .child(tr!(cx, "subagent.error_title")),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .line_height(px(17.0))
                        .text_color(theme.fg_primary)
                        .child(error.to_string()),
                ),
        );
    }

    if let Some(blocks) = &entry.preview_blocks
        && !blocks.is_empty()
    {
        has_detail = true;

        let md_ctx = MarkdownRenderContext {
            row_key: card_key.as_ref(),
            workspace_root: ctx.workspace_root,
            expanded_code_blocks: ctx.expanded_code_blocks,
            mermaid_code_blocks: ctx.mermaid_code_blocks,
            selection: None,
            stream_fade: None,
            stable_block_count: blocks.len(),
            on_copy_code: ctx.on_copy_code.as_ref().map(Rc::clone),
            on_toggle_code_expand: ctx.on_toggle_code_expand.as_ref().map(Rc::clone),
            on_toggle_mermaid_code: ctx.on_toggle_mermaid_code.as_ref().map(Rc::clone),
            on_open_image: None,
            on_open_mermaid: None,
            on_open_url: ctx.on_open_url.as_ref().map(Rc::clone),
        };

        body = body.child(
            div()
                .id(SharedString::from(format!("{card_key}-preview-scroll")))
                .w_full()
                .max_h(px(MAX_PREVIEW_HEIGHT_PX))
                .overflow_y_scroll()
                .child(render_markdown_blocks(blocks, &md_ctx, pending_md, cx)),
        );
    }

    if !has_detail {
        body = body.child(
            div()
                .text_size(px(12.0))
                .text_color(theme.fg_muted)
                .child(tr!(cx, "subagent.no_preview")),
        );
    }

    body.into_any_element()
}

fn render_metadata_pills(summary: &SubagentSummary, theme: &Theme, cx: &App) -> AnyElement {
    let (status_fg, status_bg) = subagent_status_colors(summary.status, theme);

    let mut pills = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .child(render_count_chip(
            subagent_status_label(summary.status, cx),
            status_fg,
            status_bg,
        ));

    if let Some(agent_type) = summary
        .agent_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        pills = pills.child(render_muted_pill(
            SharedString::from(agent_type.to_string()),
            theme,
        ));
    }

    if let Some(model) = summary
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        pills = pills.child(render_mono_pill(
            SharedString::from(model.to_string()),
            theme,
        ));
    }

    if let Some(effort) = summary
        .effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        pills = pills.child(render_muted_pill(
            SharedString::from(effort.to_string()),
            theme,
        ));
    }

    if let Some(tools) = summary.tool_count.filter(|&count| count > 0) {
        let label = if tools == 1 {
            tr!(cx, "subagent.tools_one")
        } else {
            tr!(cx, "subagent.tools_many", count = tools)
        };

        pills = pills.child(render_muted_pill(label, theme));
    }

    if let Some(tokens) = summary.tokens.filter(|&count| count > 0) {
        pills = pills.child(render_muted_pill(
            tr!(
                cx,
                "subagent.tokens_compact",
                tokens = format_compact_tokens(tokens)
            ),
            theme,
        ));
    }

    pills.into_any_element()
}

fn render_count_chip(label: SharedString, fg: Hsla, bg: Hsla) -> AnyElement {
    div()
        .flex_shrink_0()
        .px(px(6.0))
        .py(px(1.5))
        .rounded(px(999.0))
        .bg(bg)
        .text_size(px(11.0))
        .line_height(px(14.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .child(label)
        .into_any_element()
}

fn render_muted_pill(label: SharedString, theme: &Theme) -> AnyElement {
    div()
        .flex_shrink_0()
        .px(px(6.0))
        .py(px(1.5))
        .rounded(px(5.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_panel)
        .text_size(px(11.0))
        .line_height(px(14.0))
        .text_color(theme.fg_secondary)
        .child(label)
        .into_any_element()
}

fn render_mono_pill(label: SharedString, theme: &Theme) -> AnyElement {
    div()
        .flex_shrink_0()
        .px(px(6.0))
        .py(px(1.5))
        .rounded(px(5.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_panel)
        .font_family(theme.mono_font_family.clone())
        .text_size(px(10.5))
        .line_height(px(14.0))
        .text_color(theme.fg_secondary)
        .child(label)
        .into_any_element()
}

fn render_card_action_button<S, F>(
    id: SharedString,
    debug_selector: S,
    icon: IconName,
    tooltip: SharedString,
    icon_color: Hsla,
    hover_bg: Hsla,
    on_click: F,
) -> AnyElement
where
    S: Fn() -> String + 'static,
    F: Fn(&ClickEvent, &mut Window, &mut App) + 'static,
{
    div()
        .id(id)
        .debug_selector(debug_selector)
        .flex()
        .items_center()
        .justify_center()
        .size(px(24.0))
        .rounded(px(6.0))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .tooltip(tooltip_text(tooltip))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_click(move |event, window, cx| {
            cx.stop_propagation();

            on_click(event, window, cx);
        })
        .child(Icon::new(icon).size(px(13.0)).color(icon_color))
        .into_any_element()
}

struct GroupAggregateStats {
    status: SubagentStatus,
    running: usize,
    completed: usize,
    failed: usize,
    stopped: usize,
    total_tokens: u64,
    elapsed: Option<SharedString>,
}

fn aggregate_group_stats(entries: &[SubagentEntry], now_ms: u64) -> GroupAggregateStats {
    let mut running = 0usize;
    let mut completed = 0usize;
    let mut failed = 0usize;
    let mut stopped = 0usize;
    let mut total_tokens = 0u64;
    let mut earliest_start: Option<u64> = None;
    let mut latest_settled: Option<u64> = None;

    for entry in entries {
        let s = &entry.summary;

        match s.status {
            SubagentStatus::Pending | SubagentStatus::Running => running += 1,
            SubagentStatus::Completed => completed += 1,
            SubagentStatus::Failed => failed += 1,
            SubagentStatus::Stopped => stopped += 1,
            SubagentStatus::Idle | SubagentStatus::Unknown => {}
        }

        if let Some(tokens) = s.tokens {
            total_tokens = total_tokens.saturating_add(tokens);
        }

        if s.started_at_ms > 0 {
            let start = s.started_at_ms;

            earliest_start = Some(earliest_start.map_or(start, |cur| cur.min(start)));
        }

        if let Some(settled) = s.settled_at_ms.filter(|&ts| ts > 0) {
            latest_settled = Some(latest_settled.map_or(settled, |cur| cur.max(settled)));
        }
    }

    let status = if running > 0 {
        SubagentStatus::Running
    } else if failed > 0 {
        SubagentStatus::Failed
    } else if completed > 0 {
        SubagentStatus::Completed
    } else if stopped > 0 {
        SubagentStatus::Stopped
    } else {
        SubagentStatus::Idle
    };

    let elapsed = earliest_start.and_then(|start| {
        if running > 0 {
            Some(format_elapsed_duration(now_ms.saturating_sub(start)))
        } else {
            let end = latest_settled.filter(|&ts| ts >= start)?;
            let duration_ms = end.saturating_sub(start);

            (duration_ms >= MIN_SETTLED_DURATION_MS).then(|| format_elapsed_duration(duration_ms))
        }
    });

    GroupAggregateStats {
        status,
        running,
        completed,
        failed,
        stopped,
        total_tokens,
        elapsed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_compact_tokens_handles_ranges() {
        assert_eq!(format_compact_tokens(0), "0");
        assert_eq!(format_compact_tokens(850), "850");
        assert_eq!(format_compact_tokens(1_000), "1k");
        assert_eq!(format_compact_tokens(1_240), "1.2k");
        assert_eq!(format_compact_tokens(12_500), "12.5k");
        assert_eq!(format_compact_tokens(150_400), "150k");
        assert_eq!(format_compact_tokens(1_500_000), "1.5M");
        assert_eq!(format_compact_tokens(2_000_000), "2M");
    }

    #[test]
    fn format_subagent_elapsed_hides_short_settled_runs() {
        let mut summary = SubagentSummary {
            subagent_id: SubagentId::from("sa-1"),
            parent_subagent_id: None,
            turn: 1,
            label: "Worker".to_string(),
            agent_type: None,
            model: None,
            effort: None,
            status: SubagentStatus::Completed,
            started_at_ms: 1_000,
            settled_at_ms: Some(1_050),
            tokens: None,
            tool_count: None,
            current_operation: None,
            last_message: None,
            error: None,
            is_background: false,
            can_stop: false,
            has_transcript: true,
        };

        assert_eq!(format_subagent_elapsed(&summary, 5_000), None);

        summary.settled_at_ms = Some(3_400);

        assert_eq!(
            format_subagent_elapsed(&summary, 5_000),
            Some(SharedString::from("2s"))
        );

        summary.status = SubagentStatus::Running;
        summary.settled_at_ms = None;

        assert_eq!(
            format_subagent_elapsed(&summary, 6_000),
            Some(SharedString::from("5s"))
        );
    }
}
