//! Frameless 3-state WorkGroup and 2-level indented tool call tree.

use std::collections::HashSet;
use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, ElementId, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, StyledText, Window, div, px,
};
use nmd_protocol::chat::{ToolCallKind, ToolCallStatus, ToolDiffChangeKind, TurnOutcome};
use nmd_ui::{
    ActiveTheme, AgentDotSpinner, AnimatedDisclosureSet, CollapsibleReveal, Icon, IconName,
    ShimmerText, Theme, render_rotating_chevron, tr,
};

use crate::diff_card::{DiffCardRenderContext, render_diff_action_btn, render_diff_card};
use crate::grouper::{SemanticWorkGroup, WorkGroupRow, WorkStep, format_elapsed_duration};
use crate::highlight::HighlightRequest;
use crate::image_cache::{
    ImageDecodeRequest, ImageGalleryItem, ImageOpenHandler, render_image_thumbnail_strip,
    resolve_local_image_gallery_item,
};
use crate::plan_card::{render_plan_progress_chip, render_plan_steps_card};
use crate::selection::SelectionRenderContext;
use crate::stream_fade::{StreamFadeLookup, StreamFadeSpec};

const INITIAL_INPUT_PREVIEW_LINES: usize = 12;
const INITIAL_OUTPUT_PREVIEW_LINES: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq)]
struct WorkGroupTypography {
    primary: f32,
    thought_line_height: f32,
    step: f32,
    detail: f32,
    io_code: f32,
    io_line_height: f32,
    meta: f32,
    badge: f32,
    header_chevron: f32,
    group_chevron: f32,
}

impl WorkGroupTypography {
    fn from_theme(theme: &Theme) -> Self {
        let primary = theme.typography.transcript_font_size;
        let io_code = (primary - 1.5).max(9.5);

        Self {
            primary,
            thought_line_height: (primary * 1.54).round(),
            step: (primary - 0.5).max(10.0),
            detail: (primary - 1.0).max(9.5),
            io_code,
            io_line_height: (io_code * 1.48).round(),
            meta: (primary - 2.0).max(9.0),
            badge: (primary - 2.5).max(9.0),
            header_chevron: (primary - 0.5).max(11.0),
            group_chevron: (primary - 1.0).max(11.0),
        }
    }
}

pub type WorkToggleHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

pub type WorkCopyHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

pub struct WorkGroupRenderContext<'a> {
    pub now_ms: u64,
    pub workspace_root: Option<&'a str>,
    pub expanded_groups: &'a AnimatedDisclosureSet,
    pub expanded_plan_chips: &'a AnimatedDisclosureSet,
    pub semantic_groups: &'a AnimatedDisclosureSet,
    pub expanded_steps: &'a AnimatedDisclosureSet,
    pub expanded_diff_bodies: &'a HashSet<SharedString>,
    pub selection: Option<&'a SelectionRenderContext<'a>>,
    pub stream_fade: Option<StreamFadeLookup<'a>>,
    pub on_toggle_group: Option<WorkToggleHandler>,
    pub on_toggle_plan_chip: Option<WorkToggleHandler>,
    pub on_toggle_semantic_group: Option<WorkToggleHandler>,
    pub on_toggle_step: Option<WorkToggleHandler>,
    pub on_toggle_diff_body: Option<WorkToggleHandler>,
    pub on_copy_output: Option<WorkCopyHandler>,
    pub on_open_file: Option<WorkCopyHandler>,
    pub on_reveal_file: Option<WorkCopyHandler>,
    pub on_open_image: Option<ImageOpenHandler>,
}

/// Renders a frameless 3-state WorkGroup (Streaming shimmer single line with unmounted children,
/// Settled collapsed single line with unmounted children, or Expanded 2-level indented borderless
/// tree).
pub fn render_work_group(
    row: &WorkGroupRow,
    ctx: &WorkGroupRenderContext<'_>,
    pending_highlights: &mut Vec<HighlightRequest>,
    pending_images: &mut Vec<ImageDecodeRequest>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let typo = WorkGroupTypography::from_theme(theme);
    let is_open = ctx.expanded_groups.is_open(&row.key);
    let is_mounted = ctx.expanded_groups.is_mounted(&row.key);
    let initial_open = ctx.expanded_groups.initial_open(&row.key);
    let hover_fg = theme.fg_primary;

    let elapsed_ms = row
        .ended_at_ms
        .unwrap_or(ctx.now_ms)
        .saturating_sub(row.started_at_ms);

    let elapsed_label = format_elapsed_duration(elapsed_ms);

    let header_title: AnyElement = if row.streaming && row.waiting_approval {
        div()
            .flex()
            .items_center()
            .gap(px(5.0))
            .text_size(px(typo.primary))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.warn)
            .child(
                Icon::new(IconName::Shield)
                    .size(px(typo.primary))
                    .color(theme.warn),
            )
            .child(tr!(cx, "chat.phase_waiting_approval"))
            .into_any_element()
    } else if row.streaming {
        if !row.focus_label.is_empty() {
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .min_w_0()
                .child(
                    ShimmerText::new(
                        SharedString::from(format!("{}-shimmer", row.key)),
                        row.focus_label.clone(),
                    )
                    .active(true)
                    .font_size(px(typo.primary)),
                )
                .child(
                    div().flex_shrink_0().child(
                        ShimmerText::new(
                            SharedString::from(format!("{}-elapsed", row.key)),
                            elapsed_label,
                        )
                        .active(false)
                        .font_size(px(typo.primary)),
                    ),
                )
                .into_any_element()
        } else {
            let label = tr!(cx, "chat.working_for", duration = elapsed_label);

            ShimmerText::new(SharedString::from(format!("{}-shimmer", row.key)), label)
                .active(true)
                .font_size(px(typo.primary))
                .into_any_element()
        }
    } else {
        let settled_label = match row.outcome {
            Some(TurnOutcome::Cancelled) => tr!(cx, "chat.stopped_after", duration = elapsed_label),
            Some(TurnOutcome::Error) => tr!(cx, "chat.failed_after", duration = elapsed_label),
            None | Some(TurnOutcome::Completed) => {
                tr!(cx, "chat.worked_for", duration = elapsed_label)
            }
        };

        div()
            .text_size(px(typo.primary))
            .text_color(theme.fg_muted)
            .child(settled_label)
            .into_any_element()
    };

    let group_key = row.key.clone();

    let mut header = div()
        .id(SharedString::from(format!("{}-header", row.key)))
        .debug_selector({
            let key = row.key.clone();

            move || format!("work-group-header:{key}")
        })
        .flex()
        .items_center()
        .gap(px(6.0))
        .min_h(px(24.0))
        .cursor_pointer()
        .text_color(theme.fg_muted)
        .hover(move |s| s.text_color(hover_fg))
        .child(header_title)
        .child(render_rotating_chevron(
            SharedString::from(format!("{}-chevron", row.key)),
            is_open,
            px(typo.header_chevron),
            theme.fg_muted,
        ));

    if let Some(on_toggle) = ctx.on_toggle_group.as_ref().map(Rc::clone) {
        header = header.on_click(move |_event: &ClickEvent, window, cx| {
            on_toggle(group_key.clone(), window, cx);
        });
    }

    let show_plan_chip = !row.streaming && !row.plan_steps.is_empty();
    let plan_chip_open = show_plan_chip && ctx.expanded_plan_chips.is_open(&row.key);
    let plan_chip_mounted = show_plan_chip && ctx.expanded_plan_chips.is_mounted(&row.key);
    let plan_chip_initial_open = show_plan_chip && ctx.expanded_plan_chips.initial_open(&row.key);

    let mut header_row = div()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(px(8.0))
        .w_full()
        .child(header);

    if show_plan_chip {
        header_row = header_row.child(render_plan_progress_chip(
            &row.key,
            row.plan_completed,
            row.plan_total,
            plan_chip_open,
            ctx.on_toggle_plan_chip.as_ref().map(Rc::clone),
            cx,
        ));
    }

    let root_selector = row.key.clone();

    let mut root = div()
        .debug_selector(move || format!("work-group-root:{root_selector}"))
        .flex()
        .flex_col()
        .w_full()
        .my(px(6.0))
        .child(header_row);

    if plan_chip_mounted {
        let plan_reveal_selector = row.key.clone();

        let plan_body = div()
            .w_full()
            .pt(px(6.0))
            .pb(px(2.0))
            .child(render_plan_steps_card(
                row.key.as_ref(),
                &row.plan_steps,
                false,
                format!("plan-chip-card:{}", row.key),
                "plan-chip-step",
                cx,
            ));

        root = root.child(
            div()
                .w_full()
                .debug_selector(move || format!("plan-chip-reveal:{plan_reveal_selector}"))
                .child(
                    CollapsibleReveal::new(
                        SharedString::from(format!("{}-plan-reveal", row.key)),
                        plan_chip_open,
                        plan_body,
                    )
                    .initial_open(plan_chip_initial_open),
                ),
        );
    }

    if is_mounted {
        let mut tree = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .w_full()
            .pt(px(4.0))
            .pl(px(8.0));

        for group in &row.semantic_groups {
            tree = tree.child(render_semantic_group(
                group,
                ctx,
                theme,
                pending_highlights,
                pending_images,
                cx,
            ));
        }

        let reveal_selector = row.key.clone();

        root = root.child(
            div()
                .w_full()
                .debug_selector(move || format!("work-group-reveal:{reveal_selector}"))
                .child(
                    CollapsibleReveal::new(
                        SharedString::from(format!("{}-reveal", row.key)),
                        is_open,
                        tree,
                    )
                    .initial_open(initial_open),
                ),
        );
    }

    root.into_any_element()
}

fn render_semantic_group(
    group: &SemanticWorkGroup,
    ctx: &WorkGroupRenderContext<'_>,
    theme: &Theme,
    pending_highlights: &mut Vec<HighlightRequest>,
    pending_images: &mut Vec<ImageDecodeRequest>,
    cx: &App,
) -> AnyElement {
    let typo = WorkGroupTypography::from_theme(theme);
    let is_open = ctx.semantic_groups.is_open(&group.id);
    let is_mounted = ctx.semantic_groups.is_mounted(&group.id);
    let initial_open = ctx.semantic_groups.initial_open(&group.id);

    let hover_fg = theme.fg_primary;
    let group_id = group.id.clone();

    let mut header = div()
        .id(SharedString::from(format!("{}-sg-hdr", group.id)))
        .flex()
        .items_center()
        .gap(px(5.0))
        .min_h(px(24.0))
        .cursor_pointer()
        .text_size(px(typo.primary))
        .text_color(theme.fg_muted)
        .hover(move |s| s.text_color(hover_fg))
        .child(group.summary.clone())
        .child(render_rotating_chevron(
            SharedString::from(format!("{}-sg-chevron", group.id)),
            is_open,
            px(typo.group_chevron),
            theme.fg_muted,
        ));

    if let Some(on_toggle) = ctx.on_toggle_semantic_group.as_ref().map(Rc::clone) {
        header = header.on_click(move |_event: &ClickEvent, window, cx| {
            cx.stop_propagation();

            on_toggle(group_id.clone(), window, cx);
        });
    }

    let mut container = div().flex().flex_col().w_full().child(header);

    if is_mounted {
        let mut steps_col = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .w_full()
            .pt(px(3.0))
            .pl(px(12.0));

        for step in &group.steps {
            steps_col = steps_col.child(render_work_step(
                step,
                ctx,
                theme,
                pending_highlights,
                pending_images,
                cx,
            ));
        }

        let reveal_selector = group.id.clone();

        container = container.child(
            div()
                .w_full()
                .debug_selector(move || format!("semantic-group-reveal:{reveal_selector}"))
                .child(
                    CollapsibleReveal::new(
                        SharedString::from(format!("{}-sg-reveal", group.id)),
                        is_open,
                        steps_col,
                    )
                    .initial_open(initial_open),
                ),
        );
    }

    container.into_any_element()
}

fn render_work_step(
    step: &WorkStep,
    ctx: &WorkGroupRenderContext<'_>,
    theme: &Theme,
    pending_highlights: &mut Vec<HighlightRequest>,
    pending_images: &mut Vec<ImageDecodeRequest>,
    cx: &App,
) -> AnyElement {
    let typo = WorkGroupTypography::from_theme(theme);
    let hover_fg = theme.fg_primary;

    match step {
        WorkStep::Thought { id, item_id, text } => {
            let text_el: AnyElement = if !text.is_empty()
                && let Some(sel_ctx) = ctx.selection
            {
                let fade_spec = ctx
                    .stream_fade
                    .and_then(|lookup| lookup.params_for(item_id))
                    .map(|params| StreamFadeSpec::Keyed {
                        id: ElementId::Name(SharedString::from(format!("{id}-sf"))),
                        params,
                    });

                sel_ctx
                    .wrap_streaming_text(text.clone(), Vec::new(), Vec::new(), None, fade_spec)
                    .into_any_element()
            } else {
                text.clone().into_any_element()
            };

            div()
                .w_full()
                .pl(px(10.0))
                .py(px(2.0))
                .border_l_2()
                .border_color(theme.border_subtle)
                .text_size(px(typo.primary))
                .line_height(px(typo.thought_line_height))
                .text_color(theme.fg_muted)
                .child(text_el)
                .into_any_element()
        }
        WorkStep::Command {
            id,
            summary,
            status,
            exit_code,
            input,
            output,
            images,
        } => {
            let is_open = ctx.expanded_steps.is_open(id);
            let is_mounted = ctx.expanded_steps.is_mounted(id);
            let initial_open = ctx.expanded_steps.initial_open(id);
            let step_key = id.clone();

            let status_icon: AnyElement = match status {
                ToolCallStatus::Pending | ToolCallStatus::InProgress => {
                    AgentDotSpinner::new(SharedString::from(format!("{id}-cmd-dots")))
                        .size(px(12.0))
                        .color(theme.fg_muted)
                        .into_any_element()
                }
                ToolCallStatus::Failed | ToolCallStatus::Cancelled => {
                    Icon::new(IconName::TriangleAlert)
                        .size(px(12.0))
                        .color(theme.danger)
                        .into_any_element()
                }
                ToolCallStatus::Completed => Icon::new(IconName::Shield)
                    .size(px(12.0))
                    .color(theme.fg_muted)
                    .into_any_element(),
            };

            let mut row = div()
                .id(SharedString::from(format!("{id}-row")))
                .flex()
                .items_center()
                .gap(px(6.0))
                .min_h(px(24.0))
                .cursor_pointer()
                .hover(move |s| s.text_color(hover_fg))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(typo.step))
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "chat.ran_command")),
                )
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(typo.step))
                        .text_color(theme.fg_secondary)
                        .child(summary.clone()),
                )
                .child(status_icon);

            if let Some(code) = exit_code
                && *code != 0
            {
                row = row.child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(typo.io_code))
                        .text_color(theme.danger)
                        .child(format!("exit {code}")),
                );
            }

            if !images.is_empty() {
                row = row.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(3.0))
                        .flex_shrink_0()
                        .text_size(px(typo.meta))
                        .text_color(theme.fg_muted)
                        .child(
                            Icon::new(IconName::Image)
                                .size(px(typo.meta))
                                .color(theme.fg_muted),
                        )
                        .child(images.len().to_string()),
                );
            }

            row = row.child(render_rotating_chevron(
                SharedString::from(format!("{id}-cmd-chevron")),
                is_open,
                px(12.0),
                theme.fg_muted,
            ));

            if let Some(on_toggle) = ctx.on_toggle_step.as_ref().map(Rc::clone) {
                row = row.on_click(move |_event: &ClickEvent, window, cx| {
                    cx.stop_propagation();

                    on_toggle(step_key.clone(), window, cx);
                });
            }

            let mut col = div().flex().flex_col().w_full().child(row);

            if is_mounted {
                let reveal_selector = id.clone();

                let mut body = div().flex().flex_col().gap(px(6.0)).w_full().pt(px(4.0));

                if input.is_some() || output.is_some() || images.is_empty() {
                    body = body.child(render_tool_io_box(
                        id,
                        input.as_ref(),
                        tr!(cx, "chat.command_label"),
                        output.as_ref(),
                        images.is_empty(),
                        ctx,
                        theme,
                        cx,
                    ));
                }

                if !images.is_empty() {
                    let gallery_items: Vec<ImageGalleryItem> =
                        images.iter().map(ImageGalleryItem::from_blob_ref).collect();

                    body = body.child(render_image_thumbnail_strip(
                        &format!("{id}-cmd"),
                        &gallery_items,
                        88.0,
                        pending_images,
                        ctx.on_open_image.as_ref(),
                        cx,
                    ));
                }

                col = col.child(
                    div()
                        .w_full()
                        .debug_selector(move || format!("tool-step-reveal:{reveal_selector}"))
                        .child(
                            CollapsibleReveal::new(
                                SharedString::from(format!("{id}-cmd-reveal")),
                                is_open,
                                body,
                            )
                            .initial_open(initial_open),
                        ),
                );
            }

            col.into_any_element()
        }
        WorkStep::Read {
            id,
            path,
            display_name,
            line_hint,
            badge,
            status,
        } => {
            let local_image =
                if matches!(status, ToolCallStatus::Failed | ToolCallStatus::Cancelled) {
                    None
                } else {
                    resolve_local_image_gallery_item(
                        path.as_ref(),
                        ctx.workspace_root,
                        Some(display_name.clone()),
                    )
                };

            let mut row = div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .min_h(px(24.0))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(typo.step))
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "chat.analyzed_file")),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(typo.badge))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(badge.color(theme))
                        .child(badge.label),
                )
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(typo.step))
                        .text_color(theme.fg_secondary)
                        .child(display_name.clone()),
                );

            if let Some(hint) = line_hint {
                row = row.child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(typo.detail))
                        .text_color(theme.fg_muted)
                        .child(hint.clone()),
                );
            }

            if matches!(status, ToolCallStatus::Pending | ToolCallStatus::InProgress) {
                row = row.child(
                    AgentDotSpinner::new(SharedString::from(format!("{id}-read-dots")))
                        .size(px(12.0))
                        .color(theme.fg_muted),
                );
            } else if matches!(status, ToolCallStatus::Failed | ToolCallStatus::Cancelled) {
                row = row.child(
                    Icon::new(IconName::TriangleAlert)
                        .size(px(12.0))
                        .color(theme.danger),
                );
            } else if local_image.is_some() {
                row = row.child(
                    Icon::new(IconName::Image)
                        .size(px(11.5))
                        .color(theme.fg_muted),
                );
            }

            if let Some(image_item) = local_image {
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .child(row)
                    .child(div().w_full().pt(px(4.0)).pl(px(12.0)).child(
                        render_image_thumbnail_strip(
                            &format!("{id}-local"),
                            &[image_item],
                            88.0,
                            pending_images,
                            ctx.on_open_image.as_ref(),
                            cx,
                        ),
                    ))
                    .into_any_element()
            } else {
                row.into_any_element()
            }
        }
        WorkStep::Edit {
            id,
            summary,
            status,
        } => {
            let is_open = ctx.expanded_steps.is_open(id);
            let is_mounted = ctx.expanded_steps.is_mounted(id);
            let initial_open = ctx.expanded_steps.initial_open(id);
            let step_key = id.clone();
            let row_group = SharedString::from(format!("{id}-edit-hover-group"));
            let can_open = summary.change_kind != ToolDiffChangeKind::Deleted;

            let verb = match summary.change_kind {
                ToolDiffChangeKind::Added => tr!(cx, "chat.created_file"),
                ToolDiffChangeKind::Deleted => tr!(cx, "chat.deleted_file"),
                ToolDiffChangeKind::Edited => tr!(cx, "chat.edited_file"),
            };

            let mut left = div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .flex_1()
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(typo.step))
                        .text_color(theme.fg_muted)
                        .child(verb),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(typo.badge))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(summary.badge.color(theme))
                        .child(summary.badge.label),
                )
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(typo.step))
                        .text_color(theme.fg_secondary)
                        .child(summary.display_name.clone()),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(3.0))
                        .flex_shrink_0()
                        .text_size(px(typo.detail))
                        .font_weight(FontWeight::MEDIUM)
                        .child(
                            div()
                                .text_color(theme.diff.add_fg)
                                .child(format!("+{}", summary.added)),
                        )
                        .child(
                            div()
                                .text_color(theme.diff.del_fg)
                                .child(format!("-{}", summary.deleted)),
                        ),
                );

            if matches!(status, ToolCallStatus::Pending | ToolCallStatus::InProgress) {
                left = left.child(
                    AgentDotSpinner::new(SharedString::from(format!("{id}-edit-dots")))
                        .size(px(12.0))
                        .color(theme.fg_muted),
                );
            } else {
                left = left.child(render_rotating_chevron(
                    SharedString::from(format!("{id}-edit-chevron")),
                    is_open,
                    px(12.0),
                    theme.fg_muted,
                ));
            }

            let mut quick_actions = div().flex().items_center().gap(px(2.0)).flex_shrink_0();

            if !is_open {
                quick_actions = quick_actions
                    .opacity(0.0)
                    .group_hover(row_group.clone(), |s| s.opacity(1.0));
            }

            if let Some(on_copy) = ctx.on_copy_output.as_ref().map(Rc::clone) {
                let file_for_copy = summary.clone();
                let copy_selector_key = id.clone();

                quick_actions = quick_actions.child(render_diff_action_btn(
                    SharedString::from(format!("{id}-copy-patch")),
                    move || format!("diff-copy:{copy_selector_key}"),
                    IconName::Copy,
                    tr!(cx, "chat.copy_patch"),
                    theme,
                    move |_event, window, cx| {
                        let patch = SharedString::from(file_for_copy.to_unified_patch());

                        on_copy(patch, window, cx);
                    },
                ));
            }

            if can_open && let Some(on_open) = ctx.on_open_file.as_ref().map(Rc::clone) {
                let path = summary.path.clone();
                let open_selector_key = id.clone();

                quick_actions = quick_actions.child(render_diff_action_btn(
                    SharedString::from(format!("{id}-open-file")),
                    move || format!("diff-open:{open_selector_key}"),
                    IconName::ExternalLink,
                    tr!(cx, "chat.open_file"),
                    theme,
                    move |_event, window, cx| {
                        on_open(path.clone(), window, cx);
                    },
                ));
            }

            if let Some(on_reveal) = ctx.on_reveal_file.as_ref().map(Rc::clone) {
                let path = summary.path.clone();
                let reveal_selector_key = id.clone();

                quick_actions = quick_actions.child(render_diff_action_btn(
                    SharedString::from(format!("{id}-reveal-file")),
                    move || format!("diff-reveal:{reveal_selector_key}"),
                    IconName::Folder,
                    tr!(cx, "chat.reveal_file"),
                    theme,
                    move |_event, window, cx| {
                        on_reveal(path.clone(), window, cx);
                    },
                ));
            }

            let mut row = div()
                .id(SharedString::from(format!("{id}-edit-row")))
                .group(row_group)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .w_full()
                .min_h(px(24.0))
                .cursor_pointer()
                .child(left)
                .child(quick_actions);

            if let Some(on_toggle) = ctx.on_toggle_step.as_ref().map(Rc::clone) {
                row = row.on_click(move |_event: &ClickEvent, window, cx| {
                    cx.stop_propagation();

                    on_toggle(step_key.clone(), window, cx);
                });
            }

            let mut col = div().flex().flex_col().w_full().child(row);

            if is_mounted {
                let diff_ctx = DiffCardRenderContext {
                    card_key: id.clone(),
                    expanded_all: ctx.expanded_diff_bodies.contains(id),
                    show_header: false,
                    on_toggle_expand_all: ctx.on_toggle_diff_body.as_ref().map(Rc::clone),
                    on_copy_patch: None,
                    on_open_file: None,
                    on_reveal_file: None,
                };

                let body = div().w_full().pt(px(4.0)).child(
                    div()
                        .w_full()
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .overflow_hidden()
                        .child(render_diff_card(summary, &diff_ctx, pending_highlights, cx)),
                );

                let reveal_selector = id.clone();

                col = col.child(
                    div()
                        .w_full()
                        .debug_selector(move || format!("tool-step-reveal:{reveal_selector}"))
                        .child(
                            CollapsibleReveal::new(
                                SharedString::from(format!("{id}-edit-reveal")),
                                is_open,
                                body,
                            )
                            .initial_open(initial_open),
                        ),
                );
            }

            col.into_any_element()
        }
        WorkStep::GenericTool {
            id,
            kind,
            label,
            status,
            input,
            output,
            images,
            local_image_paths,
        } => {
            let gallery_items: Vec<ImageGalleryItem> = if !images.is_empty() {
                images.iter().map(ImageGalleryItem::from_blob_ref).collect()
            } else if matches!(status, ToolCallStatus::Failed | ToolCallStatus::Cancelled) {
                Vec::new()
            } else {
                local_image_paths
                    .iter()
                    .filter_map(|path| {
                        resolve_local_image_gallery_item(path.as_ref(), ctx.workspace_root, None)
                    })
                    .collect()
            };

            let has_detail = input.is_some() || output.is_some() || !gallery_items.is_empty();
            let is_open = has_detail && ctx.expanded_steps.is_open(id);
            let is_mounted = has_detail && ctx.expanded_steps.is_mounted(id);
            let initial_open = ctx.expanded_steps.initial_open(id);
            let step_key = id.clone();

            let verb = match kind {
                ToolCallKind::Read => tr!(cx, "chat.analyzed_file"),
                ToolCallKind::Search => tr!(cx, "chat.searched"),
                ToolCallKind::Fetch => tr!(cx, "chat.fetched"),
                _ => tr!(cx, "chat.called_tool"),
            };

            let mut row = div()
                .id(SharedString::from(format!("{id}-gen-row")))
                .flex()
                .items_center()
                .gap(px(6.0))
                .min_h(px(24.0))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(typo.step))
                        .text_color(theme.fg_muted)
                        .child(verb),
                )
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(typo.step))
                        .text_color(theme.fg_secondary)
                        .child(label.clone()),
                );

            if matches!(status, ToolCallStatus::Pending | ToolCallStatus::InProgress) {
                row = row.child(
                    AgentDotSpinner::new(SharedString::from(format!("{id}-tool-dots")))
                        .size(px(12.0))
                        .color(theme.fg_muted),
                );
            } else if matches!(status, ToolCallStatus::Failed | ToolCallStatus::Cancelled) {
                row = row.child(
                    Icon::new(IconName::TriangleAlert)
                        .size(px(12.0))
                        .color(theme.danger),
                );
            } else if has_detail {
                if !gallery_items.is_empty() {
                    row = row.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(3.0))
                            .flex_shrink_0()
                            .text_size(px(typo.meta))
                            .text_color(theme.fg_muted)
                            .child(
                                Icon::new(IconName::Image)
                                    .size(px(typo.meta))
                                    .color(theme.fg_muted),
                            )
                            .child(gallery_items.len().to_string()),
                    );
                }

                row = row.cursor_pointer().child(render_rotating_chevron(
                    SharedString::from(format!("{id}-gen-chevron")),
                    is_open,
                    px(12.0),
                    theme.fg_muted,
                ));

                if let Some(on_toggle) = ctx.on_toggle_step.as_ref().map(Rc::clone) {
                    row = row.on_click(move |_event: &ClickEvent, window, cx| {
                        cx.stop_propagation();

                        on_toggle(step_key.clone(), window, cx);
                    });
                }
            }

            let mut col = div().flex().flex_col().w_full().child(row);

            if is_mounted {
                let reveal_selector = id.clone();

                let mut body = div().flex().flex_col().gap(px(6.0)).w_full().pt(px(4.0));

                if input.is_some() || output.is_some() {
                    body = body.child(render_tool_io_box(
                        id,
                        input.as_ref(),
                        tr!(cx, "chat.input_label"),
                        output.as_ref(),
                        false,
                        ctx,
                        theme,
                        cx,
                    ));
                }

                if !gallery_items.is_empty() {
                    body = body.child(render_image_thumbnail_strip(
                        &format!("{id}-gen"),
                        &gallery_items,
                        88.0,
                        pending_images,
                        ctx.on_open_image.as_ref(),
                        cx,
                    ));
                }

                col = col.child(
                    div()
                        .w_full()
                        .debug_selector(move || format!("tool-step-reveal:{reveal_selector}"))
                        .child(
                            CollapsibleReveal::new(
                                SharedString::from(format!("{id}-gen-reveal")),
                                is_open,
                                body,
                            )
                            .initial_open(initial_open),
                        ),
                );
            }

            col.into_any_element()
        }
    }
}

/// Formats truncated tool input identically for rendering and selection extraction.
pub fn format_tool_input_display(text: &SharedString) -> SharedString {
    format_preview_lines(text, INITIAL_INPUT_PREVIEW_LINES)
}

/// Formats truncated command output identically for rendering and selection extraction.
pub fn format_command_output_display(text: &SharedString) -> SharedString {
    format_preview_lines(text, INITIAL_OUTPUT_PREVIEW_LINES)
}

fn format_preview_lines(text: &SharedString, max_lines: usize) -> SharedString {
    let all_lines: Vec<&str> = text.lines().collect();

    if all_lines.len() > max_lines {
        let mut head = all_lines[..max_lines].join("\n");

        head.push_str(&format!(
            "\n... ({} more lines)",
            all_lines.len() - max_lines
        ));

        SharedString::from(head)
    } else {
        text.clone()
    }
}

fn render_io_copy_button(
    button_id: SharedString,
    copy_payload: SharedString,
    typo: WorkGroupTypography,
    ctx: &WorkGroupRenderContext<'_>,
    theme: &Theme,
    cx: &App,
) -> AnyElement {
    let hover_bg = theme.bg_control_hover;

    let mut copy_btn = div()
        .id(button_id)
        .flex()
        .items_center()
        .gap(px(4.0))
        .min_h(px(20.0))
        .px(px(6.0))
        .py(px(2.0))
        .rounded(px(5.0))
        .text_size(px(typo.meta))
        .text_color(theme.fg_muted)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .child(
            Icon::new(IconName::Copy)
                .size(px(typo.meta))
                .color(theme.fg_muted),
        )
        .child(tr!(cx, "chat.copy"));

    if let Some(on_copy) = ctx.on_copy_output.as_ref().map(Rc::clone) {
        copy_btn = copy_btn.on_click(move |_event: &ClickEvent, window, cx| {
            on_copy(copy_payload.clone(), window, cx);
        });
    }

    copy_btn.into_any_element()
}

fn render_selectable_mono_text(
    display_text: SharedString,
    ctx: &WorkGroupRenderContext<'_>,
) -> AnyElement {
    if !display_text.is_empty()
        && let Some(sel_ctx) = ctx.selection
    {
        sel_ctx
            .wrap_text(
                StyledText::new(display_text.clone()),
                display_text,
                Vec::new(),
                None,
            )
            .into_any_element()
    } else {
        display_text.into_any_element()
    }
}

#[allow(clippy::too_many_arguments)]
fn render_tool_io_box(
    id: &SharedString,
    input: Option<&SharedString>,
    input_label: SharedString,
    output: Option<&SharedString>,
    show_no_output_placeholder: bool,
    ctx: &WorkGroupRenderContext<'_>,
    theme: &Theme,
    cx: &App,
) -> AnyElement {
    let typo = WorkGroupTypography::from_theme(theme);

    if input.is_none() && output.is_none() {
        return div()
            .w_full()
            .px(px(10.0))
            .py(px(8.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_code)
            .text_size(px(typo.detail))
            .text_color(theme.fg_muted)
            .child(tr!(cx, "chat.no_output"))
            .into_any_element();
    }

    let mut card = div()
        .flex()
        .flex_col()
        .w_full()
        .rounded(px(8.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_code)
        .overflow_hidden();

    if let Some(input_text) = input {
        let display_input = format_tool_input_display(input_text);
        let input_el = render_selectable_mono_text(display_input, ctx);

        let copy_btn = render_io_copy_button(
            SharedString::from(format!("{id}-in-copy")),
            input_text.clone(),
            typo,
            ctx,
            theme,
            cx,
        );

        card = card
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .min_h(px(26.0))
                    .px(px(10.0))
                    .py(px(3.0))
                    .border_b_1()
                    .border_color(theme.border_subtle)
                    .child(
                        div()
                            .text_size(px(typo.meta))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_muted)
                            .child(input_label),
                    )
                    .child(copy_btn),
            )
            .child(
                div()
                    .w_full()
                    .px(px(10.0))
                    .py(px(8.0))
                    .font_family(theme.mono_font_family.clone())
                    .text_size(px(typo.io_code))
                    .line_height(px(typo.io_line_height))
                    .text_color(theme.fg_primary)
                    .child(input_el),
            );
    }

    if let Some(output_text) = output {
        let display_output = format_command_output_display(output_text);
        let output_el = render_selectable_mono_text(display_output, ctx);

        let copy_btn = render_io_copy_button(
            SharedString::from(format!("{id}-out-copy")),
            output_text.clone(),
            typo,
            ctx,
            theme,
            cx,
        );

        let mut header = div()
            .flex()
            .items_center()
            .min_h(px(26.0))
            .px(px(10.0))
            .py(px(3.0))
            .border_b_1()
            .border_color(theme.border_subtle);

        if input.is_some() {
            header = header
                .border_t_1()
                .justify_between()
                .child(
                    div()
                        .text_size(px(typo.meta))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "chat.output_label")),
                )
                .child(copy_btn);
        } else {
            header = header.justify_end().child(copy_btn);
        }

        card = card.child(header).child(
            div()
                .w_full()
                .px(px(10.0))
                .py(px(8.0))
                .font_family(theme.mono_font_family.clone())
                .text_size(px(typo.io_code))
                .line_height(px(typo.io_line_height))
                .text_color(theme.fg_secondary)
                .child(output_el),
        );
    } else if show_no_output_placeholder {
        card = card.child(
            div()
                .w_full()
                .px(px(10.0))
                .py(px(8.0))
                .border_t_1()
                .border_color(theme.border_subtle)
                .text_size(px(typo.detail))
                .text_color(theme.fg_muted)
                .child(tr!(cx, "chat.no_output")),
        );
    }

    card.into_any_element()
}

#[cfg(test)]
mod tests {
    use nmd_protocol::state::{
        CHAT_FONT_SIZE_DEFAULT, TERMINAL_FONT_SIZE_DEFAULT, TERMINAL_LINE_HEIGHT_DEFAULT,
        TRANSCRIPT_FONT_SIZE_DEFAULT, TRANSCRIPT_FONT_SIZE_MAX, TRANSCRIPT_FONT_SIZE_MIN,
    };
    use nmd_protocol::theme::{DiffPalettePreference, ThemeAppearance, builtin_themes};
    use nmd_ui::{MotionConfig, Theme, ThemeContrast, TypographyScale};

    use super::WorkGroupTypography;

    fn theme_with_transcript_size(size: f32) -> Theme {
        let builtins = builtin_themes();

        Theme::resolve(
            &builtins[0],
            ThemeAppearance::Light,
            ThemeContrast::Default,
            None,
            DiffPalettePreference::FollowTheme,
            MotionConfig::default(),
            TypographyScale::new(
                CHAT_FONT_SIZE_DEFAULT,
                size,
                TERMINAL_FONT_SIZE_DEFAULT,
                TERMINAL_LINE_HEIGHT_DEFAULT,
            ),
        )
    }

    #[test]
    fn work_group_typography_scales_proportionally_and_respects_floors() {
        let default_typo = WorkGroupTypography::from_theme(&theme_with_transcript_size(
            TRANSCRIPT_FONT_SIZE_DEFAULT,
        ));

        assert!((default_typo.primary - 14.0).abs() < f32::EPSILON);
        assert!((default_typo.step - 13.5).abs() < f32::EPSILON);
        assert!((default_typo.detail - 13.0).abs() < f32::EPSILON);
        assert!((default_typo.io_code - 12.5).abs() < f32::EPSILON);
        assert!((default_typo.meta - 12.0).abs() < f32::EPSILON);
        assert!((default_typo.badge - 11.5).abs() < f32::EPSILON);

        let min_typo =
            WorkGroupTypography::from_theme(&theme_with_transcript_size(TRANSCRIPT_FONT_SIZE_MIN));

        assert!((min_typo.primary - 10.0).abs() < f32::EPSILON);
        assert!((min_typo.step - 10.0).abs() < f32::EPSILON);
        assert!((min_typo.detail - 9.5).abs() < f32::EPSILON);
        assert!((min_typo.io_code - 9.5).abs() < f32::EPSILON);
        assert!((min_typo.meta - 9.0).abs() < f32::EPSILON);
        assert!((min_typo.badge - 9.0).abs() < f32::EPSILON);

        let max_typo =
            WorkGroupTypography::from_theme(&theme_with_transcript_size(TRANSCRIPT_FONT_SIZE_MAX));

        assert!((max_typo.primary - 24.0).abs() < f32::EPSILON);
        assert!((max_typo.step - 23.5).abs() < f32::EPSILON);
        assert!((max_typo.detail - 23.0).abs() < f32::EPSILON);
        assert!((max_typo.io_code - 22.5).abs() < f32::EPSILON);
        assert!((max_typo.meta - 22.0).abs() < f32::EPSILON);
        assert!((max_typo.badge - 21.5).abs() < f32::EPSILON);
    }
}
