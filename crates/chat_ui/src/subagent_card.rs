//! Inline subagent run cards and collapsible multi-subagent group cards.

pub use nmd_base::format::format_compact_tokens;

use std::collections::HashSet;
use std::rc::Rc;

use gpui::{
    AnyElement, App, Div, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement, Pixels,
    SharedString, Styled, Window, div, px,
};
use nmd_base::format::resolve_active_or_settled_elapsed_ms;
use nmd_base::id::SubagentId;
use nmd_i18n::tr;
use nmd_protocol::chat::{SubagentOperation, SubagentStatus, SubagentSummary};
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, IconName, ScrollArea, ShimmerText, Theme, h_between,
    h_stack, render_rotating_chevron, v_flex, v_stack,
};
use rustc_hash::FxHashMap;

use crate::agent_status::{AgentStatusIcon, AgentVisualStatus, resolve_agent_visual_status};
use crate::disclosures::{
    DisclosureKind, DisclosureStateExt, DisclosureToggleHandler, attach_disclosure_toggle,
};
use crate::grouper::{SubagentEntry, SubagentGroupRow, format_elapsed_duration};
use crate::markdown::{
    MarkdownPendingRequests, MarkdownRenderContext, TableColResizeHandler, TableColWidths,
    render_markdown_blocks,
};
use crate::subagent_header::display_subagent_label;
use crate::utils::{
    card_icon_action_btn, card_shell, hover_stop_action_btn, inset_card, meta_pill, pill_chip,
    shrink0_text, text_el, trunc_text,
};

const MAX_PREVIEW_HEIGHT_PX: f32 = 220.0;
const MIN_SETTLED_DURATION_MS: u64 = 100;

pub type SubagentToggleHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

pub type SubagentActionHandler = Rc<dyn Fn(SubagentId, &mut Window, &mut App)>;

pub type SubagentTextHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

pub struct SubagentCardRenderContext<'a> {
    pub now_ms: u64,
    pub workspace_root: Option<&'a str>,
    pub attention_subagents: &'a HashSet<SubagentId>,
    pub disclosures: &'a AnimatedDisclosureSet,
    pub expanded_code_blocks: &'a HashSet<SharedString>,
    pub markdown_view_toggles: Option<&'a HashSet<SharedString>>,
    pub table_col_widths: Option<&'a FxHashMap<SharedString, TableColWidths>>,
    pub on_toggle_disclosure: Option<DisclosureToggleHandler>,
    pub on_open_subagent: Option<SubagentActionHandler>,
    pub on_stop_subagent: Option<SubagentActionHandler>,
    pub on_copy_code: Option<SubagentTextHandler>,
    pub on_toggle_code_expand: Option<SubagentToggleHandler>,
    pub on_toggle_markdown_view: Option<SubagentToggleHandler>,
    pub on_resize_table_columns: Option<TableColResizeHandler>,
    pub on_open_url: Option<SubagentTextHandler>,
}

/// Returns the trimmed operation summary text, falling back to `tool_name`.
pub(crate) fn format_operation_text(op: &SubagentOperation) -> &str {
    op.summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(op.tool_name.as_str())
}

/// Formats a subagent's live or settled elapsed duration, hiding settled durations under 100ms.
pub fn format_subagent_elapsed(summary: &SubagentSummary, now_ms: u64) -> Option<SharedString> {
    resolve_active_or_settled_elapsed_ms(
        summary.started_at_ms,
        summary.settled_at_ms,
        None,
        summary.status.is_active(),
        now_ms,
        MIN_SETTLED_DURATION_MS,
    )
    .map(format_elapsed_duration)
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

fn subagent_card_border(
    needs_attention: bool,
    is_active: bool,
    is_failed: bool,
    theme: &Theme,
) -> Hsla {
    if needs_attention {
        theme.warn.opacity(0.45)
    } else if is_active {
        theme.accent_border
    } else if is_failed {
        theme.danger.opacity(0.35)
    } else {
        theme.border_subtle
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
    let disclosure = ctx
        .disclosures
        .kind_state(DisclosureKind::SubagentGroup, row.key.as_ref());
    let stats = aggregate_group_stats(&row.entries, ctx.now_ms);
    let any_attention = row
        .entries
        .iter()
        .any(|entry| ctx.attention_subagents.contains(&entry.summary.subagent_id));
    let border_color =
        subagent_card_border(any_attention, stats.running > 0, stats.failed > 0, theme);

    let group_title = if stats.running > 0 {
        tr!(cx, "subagent.group_starting", count = row.entries.len())
    } else {
        tr!(cx, "subagent.group_started", count = row.entries.len())
    };

    let hover_bg = theme.bg_control;
    let selector_key = row.key.clone();

    let mut left = h_stack(7.0)
        .min_w_0()
        .flex_1()
        .child(render_rotating_chevron(
            SharedString::from(format!("{}-grp-chevron", row.key)),
            disclosure.open,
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
        .child(shrink0_text(13.0, theme.fg_primary, group_title).font_weight(FontWeight::MEDIUM));

    if stats.running > 0 {
        left = left.child(pill_chip(
            tr!(cx, "subagent.count_running", count = stats.running),
            theme.accent,
            theme.accent_soft,
        ));
    }

    if stats.completed > 0 {
        left = left.child(pill_chip(
            tr!(cx, "subagent.count_completed", count = stats.completed),
            theme.ok,
            theme.ok_soft,
        ));
    }

    if stats.failed > 0 {
        left = left.child(pill_chip(
            tr!(cx, "subagent.count_failed", count = stats.failed),
            theme.danger,
            theme.danger_soft,
        ));
    }

    if stats.stopped > 0 {
        left = left.child(pill_chip(
            tr!(cx, "subagent.count_stopped", count = stats.stopped),
            theme.fg_muted,
            theme.bg_control,
        ));
    }

    let mut right = h_stack(8.0)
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

    let header = attach_disclosure_toggle(
        h_between()
            .id(SharedString::from(format!("{}-grp-header", row.key)))
            .debug_selector(move || format!("subagent-group-header:{selector_key}"))
            .gap(px(10.0))
            .min_h(px(38.0))
            .px(px(12.0))
            .py(px(7.0))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .child(left)
            .child(right),
        DisclosureKind::SubagentGroup,
        row.key.clone(),
        ctx.on_toggle_disclosure.as_ref(),
    );

    let root_selector = row.key.clone();

    let bg = if any_attention {
        theme.warn_soft.opacity(0.35)
    } else {
        theme.bg_panel
    };

    let mut card = card_shell(12.0, border_color, bg, theme)
        .debug_selector(move || format!("subagent-group-card:{root_selector}"))
        .my(px(6.0))
        .child(header);

    if disclosure.mounted {
        let mut children = v_flex().w_full();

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

        card = card.child(disclosure.reveal(format!("{}-grp-reveal", row.key), children));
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
    let disclosure = ctx
        .disclosures
        .kind_state(DisclosureKind::SubagentCard, card_key.as_ref());
    let is_active = summary.status.is_active();
    let needs_attention = ctx.attention_subagents.contains(&summary.subagent_id);
    let hover_group = SharedString::from(format!("{card_key}-hover-grp"));
    let label = display_subagent_label(summary, cx);

    let show_agent_type = summary
        .agent_type
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case(label.as_ref()));

    let live_subtitle = if is_active {
        summary
            .current_operation
            .as_ref()
            .map(|op| format_operation_text(op).to_string())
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

    let mut top_row = h_stack(6.0)
        .min_w_0()
        .flex_1()
        .child(render_rotating_chevron(
            SharedString::from(format!("{card_key}-chevron")),
            disclosure.open,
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
            trunc_text(12.5, theme.fg_primary, label)
                .flex_shrink_0()
                .max_w(px(260.0))
                .font_weight(FontWeight::MEDIUM),
        );

    if let Some(agent_type) = show_agent_type {
        top_row = top_row.child(meta_pill(
            SharedString::from(agent_type.to_string()),
            false,
            theme,
        ));
    }

    if is_active && summary.is_background {
        top_row = top_row.child(pill_chip(
            tr!(cx, "subagent.background_badge"),
            theme.accent,
            theme.accent_soft,
        ));
    }

    let mut left = v_stack(2.0).min_w_0().flex_1().child(top_row);

    if !disclosure.open
        && let Some(subtitle) = live_subtitle
    {
        let subtitle_el: AnyElement = if is_active && summary.current_operation.is_some() {
            div()
                .pl(px(36.0))
                .min_w_0()
                .overflow_hidden()
                .child(
                    ShimmerText::new(SharedString::from(format!("{card_key}-live-op")), subtitle)
                        .active(true)
                        .truncate()
                        .font_size(px(11.5))
                        .colors(theme.fg_muted, theme.fg_primary),
                )
                .into_any_element()
        } else {
            let color = if summary.status == SubagentStatus::Failed {
                theme.danger
            } else {
                theme.fg_muted
            };

            trunc_text(11.5, color, subtitle)
                .pl(px(36.0))
                .into_any_element()
        };

        left = left.child(subtitle_el);
    }

    let mut right = h_stack(6.0).flex_shrink_0();

    if let Some(elapsed) = format_subagent_elapsed(summary, ctx.now_ms) {
        right = right.child(text_el(11.5, theme.fg_muted, elapsed));
    }

    if !is_active && let Some(tokens) = summary.tokens.filter(|&count| count > 0) {
        right = right.child(text_el(11.5, theme.fg_muted, format_compact_tokens(tokens)));
    }

    if is_active
        && summary.can_stop
        && let Some(on_stop) = ctx.on_stop_subagent.as_ref().map(Rc::clone)
    {
        let subagent_id = summary.subagent_id.clone();
        let selector_id = summary.subagent_id.clone();

        right = right.child(hover_stop_action_btn(
            SharedString::from(format!("{card_key}-stop")),
            Some(Box::new(move || {
                format!("subagent-card-stop:{}", selector_id.as_str())
            })),
            hover_group.clone(),
            24.0,
            13.0,
            6.0,
            tr!(cx, "subagent.stop"),
            theme,
            move |window, cx| on_stop(subagent_id.clone(), window, cx),
        ));
    }

    if summary.has_transcript
        && let Some(on_open) = ctx.on_open_subagent.as_ref().map(Rc::clone)
    {
        let subagent_id = summary.subagent_id.clone();
        let selector_id = summary.subagent_id.clone();

        right = right.child(card_icon_action_btn(
            SharedString::from(format!("{card_key}-open")),
            Some(Box::new(move || {
                format!("subagent-card-open:{}", selector_id.as_str())
            })),
            24.0,
            6.0,
            IconName::PanelBottom,
            13.0,
            theme.accent,
            theme.accent_soft,
            tr!(cx, "subagent.open_details"),
            move |_ev, window, cx| on_open(subagent_id.clone(), window, cx),
        ));
    }

    let hover_bg = theme.bg_control;
    let header_selector = summary.subagent_id.clone();

    let header = attach_disclosure_toggle(
        h_between()
            .id(SharedString::from(format!("{card_key}-header")))
            .debug_selector(move || format!("subagent-card-header:{}", header_selector.as_str()))
            .group(hover_group)
            .gap(px(8.0))
            .min_h(px(36.0))
            .px(px(12.0))
            .py(px(7.0))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .child(left)
            .child(right),
        DisclosureKind::SubagentCard,
        card_key.clone(),
        ctx.on_toggle_disclosure.as_ref(),
    );

    let card_selector = summary.subagent_id.clone();

    let mut card = if nested {
        let mut el = v_flex().relative().w_full();
        if needs_attention {
            el = el.bg(theme.warn_soft.opacity(0.30));
        }
        el
    } else {
        let border = subagent_card_border(
            needs_attention,
            is_active,
            summary.status == SubagentStatus::Failed,
            theme,
        );

        let bg = if needs_attention {
            theme.warn_soft.opacity(0.38)
        } else {
            theme.bg_panel
        };

        card_shell(14.0, border, bg, theme)
    }
    .debug_selector(move || format!("subagent-card:{}", card_selector.as_str()))
    .child(header);

    if disclosure.mounted {
        let body = render_subagent_preview_body(&card_key, entry, ctx, pending_md, cx);
        card = card.child(disclosure.reveal(format!("{card_key}-reveal"), body));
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

    let mut body = v_stack(8.0)
        .w_full()
        .px(px(12.0))
        .py(px(10.0))
        .border_t_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_control.opacity(0.35))
        .child(render_metadata_pills(summary, theme, cx));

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
            inset_card(6.0, theme.border_subtle, theme.bg_code)
                .px(px(8.0))
                .py(px(6.0))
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
            inset_card(6.0, theme.danger.opacity(0.35), theme.danger_soft)
                .gap(px(3.0))
                .px(px(10.0))
                .py(px(7.0))
                .child(
                    text_el(11.5, theme.danger, tr!(cx, "subagent.error_title"))
                        .font_weight(FontWeight::MEDIUM),
                )
                .child(text_el(12.0, theme.fg_primary, error.to_string()).line_height(px(17.0))),
        );
    }

    if let Some(blocks) = &entry.preview_blocks
        && !blocks.is_empty()
    {
        has_detail = true;

        let md_ctx = MarkdownRenderContext {
            row_key: card_key.as_ref(),
            workspace_root: ctx.workspace_root,
            local_media_epoch: 0,
            allow_local_file_images: true,
            auto_load_external_images: false,
            message_image_gallery: None,
            resolved_markdown_images: None,
            expanded_code_blocks: ctx.expanded_code_blocks,
            markdown_view_toggles: ctx.markdown_view_toggles,
            table_col_widths: ctx.table_col_widths,
            selection: None,
            stream_fade: None,
            stable_block_count: blocks.len(),
            on_copy_code: ctx.on_copy_code.as_ref().map(Rc::clone),
            on_toggle_code_expand: ctx.on_toggle_code_expand.as_ref().map(Rc::clone),
            on_toggle_markdown_view: ctx.on_toggle_markdown_view.as_ref().map(Rc::clone),
            on_resize_table_columns: ctx.on_resize_table_columns.as_ref().map(Rc::clone),
            on_open_image: None,
            on_image_context_menu: None,
            on_open_mermaid: None,
            on_open_url: ctx.on_open_url.as_ref().map(Rc::clone),
            on_open_file: None,
            html_preview_owner: None,
            on_html_preview_action: None,
        };

        body = body.child(
            ScrollArea::keyed(SharedString::from(format!("{card_key}-preview-scroll")))
                .max_h(px(MAX_PREVIEW_HEIGHT_PX))
                .child(render_markdown_blocks(blocks, &md_ctx, pending_md, cx)),
        );
    }

    if !has_detail {
        body = body.child(text_el(
            12.0,
            theme.fg_muted,
            tr!(cx, "subagent.no_preview"),
        ));
    }

    body.into_any_element()
}

fn render_metadata_pills(summary: &SubagentSummary, theme: &Theme, cx: &App) -> AnyElement {
    let (status_fg, status_bg) = subagent_status_colors(summary.status, theme);

    let pills = h_stack(6.0).flex_wrap().child(pill_chip(
        subagent_status_label(summary.status, cx),
        status_fg,
        status_bg,
    ));

    append_subagent_meta_chips(pills, summary, None, theme, cx).into_any_element()
}

/// Appends optional elapsed, agent type, model, effort, tool count, and token chips to a row.
pub(crate) fn append_subagent_meta_chips(
    mut row: Div,
    summary: &SubagentSummary,
    elapsed: Option<SharedString>,
    theme: &Theme,
    cx: &App,
) -> Div {
    if let Some(elapsed) = elapsed {
        row = row.child(meta_pill(elapsed, false, theme));
    }

    for (raw, mono) in [
        (summary.agent_type.as_deref(), false),
        (summary.model.as_deref(), true),
        (summary.effort.as_deref(), false),
    ] {
        if let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) {
            row = row.child(meta_pill(SharedString::from(val.to_string()), mono, theme));
        }
    }

    if let Some(tools) = summary.tool_count.filter(|&count| count > 0) {
        let label = if tools == 1 {
            tr!(cx, "subagent.tools_one")
        } else {
            tr!(cx, "subagent.tools_many", count = tools)
        };

        row = row.child(meta_pill(label, false, theme));
    }

    if let Some(tokens) = summary.tokens.filter(|&count| count > 0) {
        row = row.child(meta_pill(
            tr!(
                cx,
                "subagent.tokens_compact",
                tokens = format_compact_tokens(tokens)
            ),
            false,
            theme,
        ));
    }

    row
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
    let (mut running, mut completed, mut failed, mut stopped) = (0usize, 0usize, 0usize, 0usize);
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
            earliest_start =
                Some(earliest_start.map_or(s.started_at_ms, |c| c.min(s.started_at_ms)));
        }
        if let Some(settled) = s.settled_at_ms.filter(|&ts| ts > 0) {
            latest_settled = Some(latest_settled.map_or(settled, |c| c.max(settled)));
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
        resolve_active_or_settled_elapsed_ms(
            start,
            latest_settled,
            None,
            running > 0,
            now_ms,
            MIN_SETTLED_DURATION_MS,
        )
        .map(format_elapsed_duration)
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
    use crate::utils::test_subagent_summary;

    #[test]
    fn format_subagent_elapsed_hides_short_settled_runs() {
        let mut summary = test_subagent_summary("sa-1", None, "Worker", SubagentStatus::Completed);
        summary.started_at_ms = 1_000;
        summary.settled_at_ms = Some(1_050);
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
