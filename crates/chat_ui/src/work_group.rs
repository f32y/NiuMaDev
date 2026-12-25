//! Frameless 3-state WorkGroup and 2-level indented tool call tree.

use std::collections::HashSet;
use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, EntityId, FontWeight, InteractiveElement, IntoElement,
    MouseButton, ParentElement, SharedString, StatefulInteractiveElement, Styled, StyledText,
    Window, div, px,
};
use nmd_i18n::tr;
use nmd_protocol::chat::{ToolCallStatus, ToolCallType, ToolDiffChangeType, TurnOutcome};
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, CollapsibleReveal, DotPulseSpinner, FileIcon, Icon,
    IconName, ShimmerText, Theme, render_rotating_chevron,
};

use crate::chat_find::FindSegmentKey;
use crate::diff_card::{
    DiffCardRenderContext, diff_body_toggle_key, render_diff_card, render_diff_quick_actions,
    render_diff_stat_counts,
};
use crate::diff_theme::ActiveDiffTheme;
use crate::disclosures::{
    DisclosureKind, DisclosureMountQuery, DisclosureStateExt, DisclosureToggleHandler,
};
use crate::grouper::{
    SemanticWorkGroup, WorkGroupRow, WorkGroupViewedImageSource, WorkStep, format_elapsed_duration,
};
use crate::highlight::HighlightRequest;
use crate::html_frame::{
    HtmlPreviewActionHandler, peek_cached_html_height, peek_html_frame,
    render_tool_html_render_card, tool_html_render_toggle_key,
};
use crate::image_cache::{
    ImageContextMenuHandler, ImageDecodeRequest, ImageGalleryItem, ImageOpenHandler,
    ViewedImageStripItem, render_image_thumbnail_strip_with_epoch, render_viewed_images_strip,
    resolve_local_image_gallery_item,
};
use crate::plan_card::{render_plan_chip_reveal, render_plan_progress_chip};
use crate::selection::{FindSegmentLookup, SelectionRenderContext};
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
    file_icon: f32,
    header_chevron: f32,
    group_chevron: f32,
}

impl WorkGroupTypography {
    fn from_theme(theme: &Theme) -> Self {
        let primary = theme.typography.compact_font_size;
        let io_code = (primary - 1.5).max(9.5);

        Self {
            primary,
            thought_line_height: (primary * 1.54).round(),
            step: (primary - 0.5).max(10.0),
            detail: (primary - 1.0).max(9.5),
            io_code,
            io_line_height: (io_code * 1.48).round(),
            meta: (primary - 2.0).max(9.0),
            file_icon: (primary + 0.5).max(12.0),
            header_chevron: (primary - 0.5).max(11.0),
            group_chevron: (primary - 1.0).max(11.0),
        }
    }
}

pub type WorkToggleHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

pub type WorkCopyHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

pub struct WorkGroupRenderContext<'a> {
    pub now_ms: u64,
    pub owner_id: Option<EntityId>,
    pub workspace_root: Option<&'a str>,
    pub local_media_epoch: u64,
    pub disclosures: &'a AnimatedDisclosureSet,
    pub markdown_view_toggles: Option<&'a HashSet<SharedString>>,
    pub selection: Option<&'a SelectionRenderContext<'a>>,
    pub stream_fade: Option<StreamFadeLookup<'a>>,
    pub on_toggle_disclosure: Option<DisclosureToggleHandler>,
    pub on_toggle_markdown_view: Option<WorkToggleHandler>,
    pub on_copy_output: Option<WorkCopyHandler>,
    pub on_open_file: Option<WorkCopyHandler>,
    pub on_reveal_file: Option<WorkCopyHandler>,
    pub on_open_image: Option<ImageOpenHandler>,
    pub on_image_context_menu: Option<ImageContextMenuHandler>,
    /// Dedicated lifecycle handler (`Open` / `Close` / `Reload` with `HtmlFrameSource`) for
    /// built-in `html_render` artifact cards; state toggles reuse `markdown_view_toggles`.
    pub on_html_preview_action: Option<HtmlPreviewActionHandler>,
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
    let is_open = ctx
        .disclosures
        .is_kind_open(DisclosureKind::WorkGroup, row.key.as_ref());
    let is_mounted = ctx
        .disclosures
        .is_kind_mounted(DisclosureKind::WorkGroup, row.key.as_ref());

    let initial_open = ctx
        .disclosures
        .kind_initial_open(DisclosureKind::WorkGroup, row.key.as_ref());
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
                    .truncate()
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
                .truncate()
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
        .min_w_0()
        .max_w_full()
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

    if let Some(on_toggle) = ctx.on_toggle_disclosure.as_ref().map(Rc::clone) {
        header = header.on_click(move |_event: &ClickEvent, window, cx| {
            on_toggle(DisclosureKind::WorkGroup, group_key.clone(), window, cx);
        });
    }

    let show_plan_chip = !row.streaming && !row.plan_steps.is_empty();
    let plan_chip_open = show_plan_chip
        && ctx
            .disclosures
            .is_kind_open(DisclosureKind::PlanChip, row.key.as_ref());

    let plan_chip_mounted = show_plan_chip
        && ctx
            .disclosures
            .is_kind_mounted(DisclosureKind::PlanChip, row.key.as_ref());
    let plan_chip_initial_open = show_plan_chip
        && ctx
            .disclosures
            .kind_initial_open(DisclosureKind::PlanChip, row.key.as_ref());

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
            ctx.on_toggle_disclosure.as_ref().map(Rc::clone),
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
        root = root.child(render_plan_chip_reveal(
            &row.key,
            &row.plan_steps,
            plan_chip_open,
            plan_chip_initial_open,
            cx,
        ));
    }

    if is_mounted {
        let mut tree = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .w_full()
            .pt(px(4.0))
            .pl(px(8.0));

        for (group_idx, group) in row.semantic_groups.iter().enumerate() {
            tree = tree.child(render_semantic_group(
                group,
                group_idx,
                typo,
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

    // Keep viewed/emitted tool images visible below the collapsible step tree in both
    // collapsed and expanded states so toggling details never drops inline previews.
    if !row.viewed_images.is_empty() {
        let viewed_items: Vec<ViewedImageStripItem> = row
            .viewed_images
            .iter()
            .filter_map(|entry| {
                let item = match &entry.source {
                    WorkGroupViewedImageSource::Blob(blob) => ImageGalleryItem::from_blob_ref(blob),
                    WorkGroupViewedImageSource::LocalPath { path, display_name } => {
                        resolve_local_image_gallery_item(
                            path.as_ref(),
                            ctx.workspace_root,
                            Some(display_name.clone()),
                        )?
                    }
                };

                Some(ViewedImageStripItem {
                    item,
                    pending: entry.pending,
                })
            })
            .collect();

        if !viewed_items.is_empty() {
            let strip_selector = row.key.clone();

            root = root.child(
                div()
                    .w_full()
                    .pt(px(6.0))
                    .debug_selector(move || format!("work-group-viewed-images:{strip_selector}"))
                    .child(render_viewed_images_strip(
                        &row.key,
                        &viewed_items,
                        220.0,
                        140.0,
                        ctx.local_media_epoch,
                        pending_images,
                        ctx.on_open_image.as_ref(),
                        ctx.on_image_context_menu.as_ref(),
                        cx,
                    )),
            );
        }
    }

    // Keep built-in `html_render` artifact cards visible below the step tree in both collapsed
    // and expanded states. Cards default to an unloaded placeholder until manually previewed.
    if !row.html_renders.is_empty() {
        let html_selector = row.key.clone();

        let mut stack = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .w_full()
            .pt(px(8.0))
            .debug_selector(move || format!("work-group-html-renders:{html_selector}"));

        for render in &row.html_renders {
            let toggle_key =
                tool_html_render_toggle_key(row.key.as_ref(), render.render_id.as_str());
            let is_open = ctx
                .markdown_view_toggles
                .is_some_and(|set| set.contains(&toggle_key));

            let snapshot = if is_open {
                ctx.owner_id
                    .and_then(|owner_id| peek_html_frame(owner_id, &toggle_key, cx))
            } else {
                None
            };

            let cached_height = peek_cached_html_height(&render.render_id, cx);

            stack = stack.child(render_tool_html_render_card(
                row.key.as_ref(),
                render,
                is_open,
                snapshot,
                cached_height,
                ctx.on_html_preview_action.as_ref(),
                ctx.on_copy_output.as_ref(),
                cx,
            ));
        }

        root = root.child(stack);
    }

    root.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_semantic_group(
    group: &SemanticWorkGroup,
    group_idx: usize,
    typo: WorkGroupTypography,
    ctx: &WorkGroupRenderContext<'_>,
    theme: &Theme,
    pending_highlights: &mut Vec<HighlightRequest>,
    pending_images: &mut Vec<ImageDecodeRequest>,
    cx: &App,
) -> AnyElement {
    let is_open = ctx
        .disclosures
        .is_kind_open(DisclosureKind::SemanticGroup, group.id.as_ref());
    let is_mounted = ctx
        .disclosures
        .is_kind_mounted(DisclosureKind::SemanticGroup, group.id.as_ref());
    let initial_open = ctx
        .disclosures
        .kind_initial_open(DisclosureKind::SemanticGroup, group.id.as_ref());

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

    if let Some(on_toggle) = ctx.on_toggle_disclosure.as_ref().map(Rc::clone) {
        header = header
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            })
            .on_click(move |_event: &ClickEvent, window, cx| {
                cx.stop_propagation();
                on_toggle(DisclosureKind::SemanticGroup, group_id.clone(), window, cx);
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

        for (step_idx, step) in group.steps.iter().enumerate() {
            steps_col = steps_col.child(render_work_step(
                step,
                group_idx,
                step_idx,
                typo,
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

#[allow(clippy::too_many_arguments)]
fn render_work_step(
    step: &WorkStep,
    group_idx: usize,
    step_idx: usize,
    typo: WorkGroupTypography,
    ctx: &WorkGroupRenderContext<'_>,
    theme: &Theme,
    pending_highlights: &mut Vec<HighlightRequest>,
    pending_images: &mut Vec<ImageDecodeRequest>,
    cx: &App,
) -> AnyElement {
    let hover_fg = theme.fg_primary;

    match step {
        WorkStep::Thought { id, item_id, text } => {
            let text_el: AnyElement = if !text.is_empty()
                && let Some(sel_ctx) = ctx.selection
            {
                let fade_spec = ctx
                    .stream_fade
                    .and_then(|lookup| lookup.binding_for(item_id))
                    .map(|binding| StreamFadeSpec::Keyed {
                        segment: id.clone(),
                        binding,
                    });

                sel_ctx
                    .wrap_streaming_text(
                        text.clone(),
                        Vec::new(),
                        Vec::new(),
                        None,
                        fade_spec,
                        Some(FindSegmentLookup::Full(FindSegmentKey::work_thought(
                            group_idx, step_idx,
                        ))),
                    )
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
            input_display,
            output,
            output_display,
            images,
        } => {
            let is_open = ctx
                .disclosures
                .is_kind_open(DisclosureKind::ToolStep, id.as_ref());
            let is_mounted = ctx
                .disclosures
                .is_kind_mounted(DisclosureKind::ToolStep, id.as_ref());
            let initial_open = ctx
                .disclosures
                .kind_initial_open(DisclosureKind::ToolStep, id.as_ref());
            let step_key = id.clone();

            let status_icon: AnyElement = match status {
                ToolCallStatus::Pending | ToolCallStatus::InProgress => {
                    DotPulseSpinner::new(SharedString::from(format!("{id}-cmd-dots")))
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
                        .child(tr!(cx, "background_task.exit_code", code = *code)),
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

            if let Some(on_toggle) = ctx.on_toggle_disclosure.as_ref().map(Rc::clone) {
                row = row
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        window.prevent_default();
                        cx.stop_propagation();
                    })
                    .on_click(move |_event: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        on_toggle(DisclosureKind::ToolStep, step_key.clone(), window, cx);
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
                        input_display.as_ref(),
                        tr!(cx, "chat.command_label"),
                        output.as_ref(),
                        output_display.as_ref(),
                        images.is_empty(),
                        typo,
                        ctx,
                        theme,
                        cx,
                    ));
                }

                if !images.is_empty() {
                    let gallery_items: Vec<ImageGalleryItem> =
                        images.iter().map(ImageGalleryItem::from_blob_ref).collect();

                    body = body.child(render_image_thumbnail_strip_with_epoch(
                        &format!("{id}-cmd"),
                        &gallery_items,
                        88.0,
                        ctx.local_media_epoch,
                        pending_images,
                        ctx.on_open_image.as_ref(),
                        ctx.on_image_context_menu.as_ref(),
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
            icon,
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
                .child(FileIcon::new(*icon).size(px(typo.file_icon)))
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
                    DotPulseSpinner::new(SharedString::from(format!("{id}-read-dots")))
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
                        render_image_thumbnail_strip_with_epoch(
                            &format!("{id}-local"),
                            &[image_item],
                            88.0,
                            ctx.local_media_epoch,
                            pending_images,
                            ctx.on_open_image.as_ref(),
                            ctx.on_image_context_menu.as_ref(),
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
            let is_open = ctx
                .disclosures
                .is_kind_open(DisclosureKind::ToolStep, id.as_ref());
            let is_mounted = ctx
                .disclosures
                .is_kind_mounted(DisclosureKind::ToolStep, id.as_ref());
            let initial_open = ctx
                .disclosures
                .kind_initial_open(DisclosureKind::ToolStep, id.as_ref());
            let step_key = id.clone();
            let row_group = SharedString::from(format!("{id}-edit-hover-group"));
            let can_open = summary.change_type != ToolDiffChangeType::Deleted;

            let verb = match summary.change_type {
                ToolDiffChangeType::Added => tr!(cx, "chat.created_file"),
                ToolDiffChangeType::Deleted => tr!(cx, "chat.deleted_file"),
                ToolDiffChangeType::Edited => tr!(cx, "chat.edited_file"),
            };

            let mut file_icon = FileIcon::new(summary.icon).size(px(typo.file_icon));

            if !can_open {
                file_icon = file_icon.opacity(0.65);
            }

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
                .child(file_icon)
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
                .child(render_diff_stat_counts(
                    summary.added,
                    summary.deleted,
                    px(typo.detail),
                    cx.diff_theme(),
                ));

            if matches!(status, ToolCallStatus::Pending | ToolCallStatus::InProgress) {
                left = left.child(
                    DotPulseSpinner::new(SharedString::from(format!("{id}-edit-dots")))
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

            let quick_actions = render_diff_quick_actions(
                id,
                row_group.clone(),
                is_open,
                can_open,
                summary,
                "open-file",
                "diff-open",
                "reveal-file",
                "diff-reveal",
                ctx.on_copy_output.as_ref(),
                ctx.on_open_file.as_ref(),
                ctx.on_reveal_file.as_ref(),
                theme,
                cx,
            );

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

            if let Some(on_toggle) = ctx.on_toggle_disclosure.as_ref().map(Rc::clone) {
                row = row
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        window.prevent_default();
                        cx.stop_propagation();
                    })
                    .on_click(move |_event: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        on_toggle(DisclosureKind::ToolStep, step_key.clone(), window, cx);
                    });
            }

            let mut col = div().flex().flex_col().w_full().child(row);

            if is_mounted {
                let diff_toggle_key = diff_body_toggle_key(id.as_ref());

                let diff_ctx = DiffCardRenderContext {
                    card_key: id.clone(),
                    expanded_all: ctx
                        .markdown_view_toggles
                        .is_some_and(|set| set.contains(&diff_toggle_key)),
                    on_toggle_expand_all: ctx.on_toggle_markdown_view.as_ref().map(Rc::clone),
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
            ty,
            label,
            status,
            input,
            input_display,
            output,
            output_display,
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
            let is_open = has_detail
                && ctx
                    .disclosures
                    .is_kind_open(DisclosureKind::ToolStep, id.as_ref());

            let is_mounted = has_detail
                && ctx
                    .disclosures
                    .is_kind_mounted(DisclosureKind::ToolStep, id.as_ref());
            let initial_open = ctx
                .disclosures
                .kind_initial_open(DisclosureKind::ToolStep, id.as_ref());
            let step_key = id.clone();

            let verb = match ty {
                ToolCallType::Read => tr!(cx, "chat.analyzed_file"),
                ToolCallType::Search => tr!(cx, "chat.searched"),
                ToolCallType::Fetch => tr!(cx, "chat.fetched"),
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
                    DotPulseSpinner::new(SharedString::from(format!("{id}-tool-dots")))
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

                if let Some(on_toggle) = ctx.on_toggle_disclosure.as_ref().map(Rc::clone) {
                    row = row
                        .on_mouse_down(MouseButton::Left, |_, window, cx| {
                            window.prevent_default();
                            cx.stop_propagation();
                        })
                        .on_click(move |_event: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            on_toggle(DisclosureKind::ToolStep, step_key.clone(), window, cx);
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
                        input_display.as_ref(),
                        tr!(cx, "chat.input_label"),
                        output.as_ref(),
                        output_display.as_ref(),
                        false,
                        typo,
                        ctx,
                        theme,
                        cx,
                    ));
                }

                if !gallery_items.is_empty() {
                    body = body.child(render_image_thumbnail_strip_with_epoch(
                        &format!("{id}-gen"),
                        &gallery_items,
                        88.0,
                        ctx.local_media_epoch,
                        pending_images,
                        ctx.on_open_image.as_ref(),
                        ctx.on_image_context_menu.as_ref(),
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
    let mut lines = text.lines();
    let mut head = String::new();

    for (kept, line) in lines.by_ref().take(max_lines).enumerate() {
        if kept > 0 {
            head.push('\n');
        }
        head.push_str(line);
    }

    let remaining = lines.count();

    if remaining > 0 {
        use std::fmt::Write;

        let _ = write!(head, "\n... ({remaining} more lines)");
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
    input_display: Option<&SharedString>,
    input_label: SharedString,
    output: Option<&SharedString>,
    output_display: Option<&SharedString>,
    show_no_output_placeholder: bool,
    typo: WorkGroupTypography,
    ctx: &WorkGroupRenderContext<'_>,
    theme: &Theme,
    cx: &App,
) -> AnyElement {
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
        let display_input = input_display
            .cloned()
            .unwrap_or_else(|| format_tool_input_display(input_text));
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
        let display_output = output_display
            .cloned()
            .unwrap_or_else(|| format_command_output_display(output_text));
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
        CHAT_FONT_SIZE_DEFAULT, TRANSCRIPT_FONT_SIZE_DEFAULT, TRANSCRIPT_FONT_SIZE_MAX,
        TRANSCRIPT_FONT_SIZE_MIN,
    };
    use nmd_ui::{Theme, TypographyScale};

    use super::WorkGroupTypography;

    fn theme_with_transcript_size(size: f32) -> Theme {
        Theme::default_light().with_typography(TypographyScale::new(CHAT_FONT_SIZE_DEFAULT, size))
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
        assert!((default_typo.file_icon - 14.5).abs() < f32::EPSILON);

        let min_typo =
            WorkGroupTypography::from_theme(&theme_with_transcript_size(TRANSCRIPT_FONT_SIZE_MIN));
        assert!((min_typo.primary - 10.0).abs() < f32::EPSILON);
        assert!((min_typo.step - 10.0).abs() < f32::EPSILON);
        assert!((min_typo.detail - 9.5).abs() < f32::EPSILON);
        assert!((min_typo.io_code - 9.5).abs() < f32::EPSILON);
        assert!((min_typo.meta - 9.0).abs() < f32::EPSILON);
        assert!((min_typo.file_icon - 12.0).abs() < f32::EPSILON);

        let max_typo =
            WorkGroupTypography::from_theme(&theme_with_transcript_size(TRANSCRIPT_FONT_SIZE_MAX));
        assert!((max_typo.primary - 24.0).abs() < f32::EPSILON);
        assert!((max_typo.step - 23.5).abs() < f32::EPSILON);
        assert!((max_typo.detail - 23.0).abs() < f32::EPSILON);
        assert!((max_typo.io_code - 22.5).abs() < f32::EPSILON);
        assert!((max_typo.meta - 22.0).abs() < f32::EPSILON);
        assert!((max_typo.file_icon - 24.5).abs() < f32::EPSILON);
    }
}
