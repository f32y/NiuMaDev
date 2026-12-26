//! Frameless 3-state WorkGroup and 2-level indented tool call tree.

use std::collections::HashSet;
use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, Div, EntityId, FontWeight, Hsla, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, StyledText, Window, div, px,
};
use nmd_base::id::TranscriptItemId;
use nmd_i18n::tr;
use nmd_protocol::chat::{BlobRef, ToolCallStatus, ToolCallType, ToolDiffChangeType, TurnOutcome};
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, DotPulseSpinner, FileIcon, FileIconId, Icon, IconName,
    ShimmerText, Theme, h_between, h_stack, render_rotating_chevron, v_flex, v_stack,
};

use crate::chat_find::FindSegmentKey;
use crate::diff_card::{
    DiffCardRenderContext, diff_body_toggle_key, render_diff_card, render_diff_quick_actions,
    render_diff_stat_counts,
};
use crate::diff_stats::FileDiffSummary;
use crate::diff_theme::ActiveDiffTheme;
use crate::disclosures::{
    DisclosureKind, DisclosureState, DisclosureStateExt, DisclosureToggleHandler,
    attach_disclosure_toggle,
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
use crate::utils::{disclosure_reveal_box, inset_card, shrink0_text, text_el, trunc_text};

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
    let disclosure = ctx
        .disclosures
        .kind_state(DisclosureKind::WorkGroup, row.key.as_ref());
    let hover_fg = theme.fg_primary;
    let elapsed_ms = row
        .ended_at_ms
        .unwrap_or(ctx.now_ms)
        .saturating_sub(row.started_at_ms);
    let elapsed_label = format_elapsed_duration(elapsed_ms);

    let header_title: AnyElement = if row.streaming && row.waiting_approval {
        h_stack(5.0)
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
            h_stack(8.0)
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

        text_el(typo.primary, theme.fg_muted, settled_label).into_any_element()
    };

    let hdr_key = row.key.clone();

    let header = attach_disclosure_toggle(
        h_stack(6.0)
            .id(SharedString::from(format!("{}-header", row.key)))
            .debug_selector(move || format!("work-group-header:{hdr_key}"))
            .min_w_0()
            .max_w_full()
            .min_h(px(24.0))
            .cursor_pointer()
            .text_color(theme.fg_muted)
            .hover(move |s| s.text_color(hover_fg))
            .child(header_title)
            .child(render_rotating_chevron(
                SharedString::from(format!("{}-chevron", row.key)),
                disclosure.open,
                px(typo.header_chevron),
                theme.fg_muted,
            )),
        DisclosureKind::WorkGroup,
        row.key.clone(),
        ctx.on_toggle_disclosure.as_ref(),
    );

    let show_plan_chip = !row.streaming && !row.plan_steps.is_empty();

    let plan_chip = if show_plan_chip {
        ctx.disclosures
            .kind_state(DisclosureKind::PlanChip, row.key.as_ref())
    } else {
        DisclosureState::default()
    };

    let mut header_row = h_stack(8.0).flex_wrap().w_full().child(header);

    if show_plan_chip {
        header_row = header_row.child(render_plan_progress_chip(
            &row.key,
            row.plan_completed,
            row.plan_total,
            plan_chip.open,
            ctx.on_toggle_disclosure.as_ref().map(Rc::clone),
            cx,
        ));
    }

    let root_selector = row.key.clone();

    let mut root = v_flex()
        .debug_selector(move || format!("work-group-root:{root_selector}"))
        .w_full()
        .my(px(6.0))
        .child(header_row);

    if plan_chip.mounted {
        root = root.child(render_plan_chip_reveal(
            &row.key,
            &row.plan_steps,
            plan_chip.open,
            plan_chip.initial_open,
            cx,
        ));
    }

    if disclosure.mounted {
        let env = StepEnv {
            typo,
            ctx,
            theme,
            cx,
        };

        let mut tree = v_stack(4.0).w_full().pt(px(4.0)).pl(px(8.0));

        for (group_idx, group) in row.semantic_groups.iter().enumerate() {
            tree = tree.child(render_semantic_group(
                group,
                group_idx,
                &env,
                pending_highlights,
                pending_images,
            ));
        }

        let reveal_selector = row.key.clone();

        root = root.child(disclosure_reveal_box(
            move || format!("work-group-reveal:{reveal_selector}"),
            format!("{}-reveal", row.key),
            disclosure,
            tree,
        ));
    }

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

    if !row.html_renders.is_empty() {
        let html_selector = row.key.clone();
        let mut stack = v_stack(8.0)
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

#[derive(Clone, Copy)]
struct StepEnv<'a, 'b> {
    typo: WorkGroupTypography,
    ctx: &'a WorkGroupRenderContext<'b>,
    theme: &'a Theme,
    cx: &'a App,
}

struct ToolIoSpec<'a> {
    input: Option<&'a SharedString>,
    input_display: Option<&'a SharedString>,
    input_label: SharedString,
    output: Option<&'a SharedString>,
    output_display: Option<&'a SharedString>,
    show_empty_placeholder: bool,
}

fn render_semantic_group(
    group: &SemanticWorkGroup,
    group_idx: usize,
    env: &StepEnv<'_, '_>,
    pending_highlights: &mut Vec<HighlightRequest>,
    pending_images: &mut Vec<ImageDecodeRequest>,
) -> AnyElement {
    let disclosure = env
        .ctx
        .disclosures
        .kind_state(DisclosureKind::SemanticGroup, group.id.as_ref());
    let hover_fg = env.theme.fg_primary;

    let header = attach_disclosure_toggle(
        h_stack(5.0)
            .id(SharedString::from(format!("{}-sg-hdr", group.id)))
            .min_h(px(24.0))
            .cursor_pointer()
            .text_size(px(env.typo.primary))
            .text_color(env.theme.fg_muted)
            .hover(move |s| s.text_color(hover_fg))
            .child(group.summary.clone())
            .child(render_rotating_chevron(
                SharedString::from(format!("{}-sg-chevron", group.id)),
                disclosure.open,
                px(env.typo.group_chevron),
                env.theme.fg_muted,
            )),
        DisclosureKind::SemanticGroup,
        group.id.clone(),
        env.ctx.on_toggle_disclosure.as_ref(),
    );

    let mut container = v_flex().w_full().child(header);

    if disclosure.mounted {
        let mut steps_col = v_stack(4.0).w_full().pt(px(3.0)).pl(px(12.0));

        for (step_idx, step) in group.steps.iter().enumerate() {
            steps_col = steps_col.child(render_work_step(
                step,
                group_idx,
                step_idx,
                env,
                pending_highlights,
                pending_images,
            ));
        }

        let reveal_selector = group.id.clone();

        container = container.child(disclosure_reveal_box(
            move || format!("semantic-group-reveal:{reveal_selector}"),
            format!("{}-sg-reveal", group.id),
            disclosure,
            steps_col,
        ));
    }

    container.into_any_element()
}

fn step_verb_el(verb: SharedString, env: &StepEnv<'_, '_>) -> Div {
    shrink0_text(env.typo.step, env.theme.fg_muted, verb)
}

fn step_target_el(text: SharedString, env: &StepEnv<'_, '_>) -> Div {
    trunc_text(env.typo.step, env.theme.fg_secondary, text)
}

fn step_image_count_badge(count: usize, env: &StepEnv<'_, '_>) -> Div {
    h_stack(3.0)
        .flex_shrink_0()
        .text_size(px(env.typo.meta))
        .text_color(env.theme.fg_muted)
        .child(
            Icon::new(IconName::Image)
                .size(px(env.typo.meta))
                .color(env.theme.fg_muted),
        )
        .child(count.to_string())
}

fn step_active_or_error_icon(
    id: &SharedString,
    dots_suffix: &str,
    status: ToolCallStatus,
    theme: &Theme,
) -> Option<AnyElement> {
    match status {
        ToolCallStatus::Pending | ToolCallStatus::InProgress => Some(
            DotPulseSpinner::new(SharedString::from(format!("{id}-{dots_suffix}")))
                .size(px(12.0))
                .color(theme.fg_muted)
                .into_any_element(),
        ),
        ToolCallStatus::Failed | ToolCallStatus::Cancelled => Some(
            Icon::new(IconName::TriangleAlert)
                .size(px(12.0))
                .color(theme.danger)
                .into_any_element(),
        ),
        ToolCallStatus::Completed => None,
    }
}

fn render_work_step(
    step: &WorkStep,
    group_idx: usize,
    step_idx: usize,
    env: &StepEnv<'_, '_>,
    pending_highlights: &mut Vec<HighlightRequest>,
    pending_images: &mut Vec<ImageDecodeRequest>,
) -> AnyElement {
    match step {
        WorkStep::Thought { id, item_id, text } => {
            render_thought_step(id, item_id, text, group_idx, step_idx, env)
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
        } => render_command_step(
            id,
            summary,
            *status,
            *exit_code,
            ToolIoSpec {
                input: input.as_ref(),
                input_display: input_display.as_ref(),
                input_label: tr!(env.cx, "chat.command_label"),
                output: output.as_ref(),
                output_display: output_display.as_ref(),
                show_empty_placeholder: true,
            },
            images,
            env,
            pending_images,
        ),
        WorkStep::Read {
            id,
            path,
            display_name,
            line_hint,
            icon,
            status,
        } => render_read_step(
            id,
            path,
            display_name,
            line_hint.as_ref(),
            *icon,
            *status,
            env,
            pending_images,
        ),
        WorkStep::Edit {
            id,
            summary,
            status,
        } => render_edit_step(id, summary, *status, env, pending_highlights),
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
        } => render_generic_tool_step(
            id,
            *ty,
            label,
            *status,
            ToolIoSpec {
                input: input.as_ref(),
                input_display: input_display.as_ref(),
                input_label: tr!(env.cx, "chat.input_label"),
                output: output.as_ref(),
                output_display: output_display.as_ref(),
                show_empty_placeholder: false,
            },
            images,
            local_image_paths,
            env,
            pending_images,
        ),
    }
}

fn render_thought_step(
    id: &SharedString,
    item_id: &TranscriptItemId,
    text: &SharedString,
    group_idx: usize,
    step_idx: usize,
    env: &StepEnv<'_, '_>,
) -> AnyElement {
    let text_el: AnyElement = if !text.is_empty()
        && let Some(sel_ctx) = env.ctx.selection
    {
        let fade_spec = env
            .ctx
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
        .border_color(env.theme.border_subtle)
        .text_size(px(env.typo.primary))
        .line_height(px(env.typo.thought_line_height))
        .text_color(env.theme.fg_muted)
        .child(text_el)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn wrap_tool_step_reveal(
    row: impl IntoElement,
    id: &SharedString,
    reveal_suffix: &str,
    thumb_suffix: &str,
    disclosure: DisclosureState,
    io: &ToolIoSpec<'_>,
    build_gallery: impl FnOnce() -> Vec<ImageGalleryItem>,
    env: &StepEnv<'_, '_>,
    pending_images: &mut Vec<ImageDecodeRequest>,
) -> AnyElement {
    let mut col = v_flex().w_full().child(row);

    if disclosure.mounted {
        let gallery_items = build_gallery();
        let mut body = v_stack(6.0).w_full().pt(px(4.0));

        if io.input.is_some()
            || io.output.is_some()
            || (io.show_empty_placeholder && gallery_items.is_empty())
        {
            body = body.child(render_tool_io_box(
                id,
                io,
                io.show_empty_placeholder && gallery_items.is_empty(),
                env,
            ));
        }

        if !gallery_items.is_empty() {
            body = body.child(render_image_thumbnail_strip_with_epoch(
                &format!("{id}-{thumb_suffix}"),
                &gallery_items,
                88.0,
                env.ctx.local_media_epoch,
                pending_images,
                env.ctx.on_open_image.as_ref(),
                env.ctx.on_image_context_menu.as_ref(),
                env.cx,
            ));
        }

        let reveal_selector = id.clone();

        col = col.child(disclosure_reveal_box(
            move || format!("tool-step-reveal:{reveal_selector}"),
            format!("{id}-{reveal_suffix}"),
            disclosure,
            body,
        ));
    }

    col.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_command_step(
    id: &SharedString,
    summary: &SharedString,
    status: ToolCallStatus,
    exit_code: Option<i32>,
    io: ToolIoSpec<'_>,
    images: &[BlobRef],
    env: &StepEnv<'_, '_>,
    pending_images: &mut Vec<ImageDecodeRequest>,
) -> AnyElement {
    let hover_fg = env.theme.fg_primary;
    let disclosure = env
        .ctx
        .disclosures
        .kind_state(DisclosureKind::ToolStep, id.as_ref());

    let status_icon =
        step_active_or_error_icon(id, "cmd-dots", status, env.theme).unwrap_or_else(|| {
            Icon::new(IconName::Shield)
                .size(px(12.0))
                .color(env.theme.fg_muted)
                .into_any_element()
        });

    let mut row = h_stack(6.0)
        .id(SharedString::from(format!("{id}-row")))
        .min_h(px(24.0))
        .cursor_pointer()
        .hover(move |s| s.text_color(hover_fg))
        .child(step_verb_el(tr!(env.cx, "chat.ran_command"), env))
        .child(step_target_el(summary.clone(), env))
        .child(status_icon);

    if let Some(code) = exit_code
        && code != 0
    {
        row = row.child(shrink0_text(
            env.typo.io_code,
            env.theme.danger,
            tr!(env.cx, "background_task.exit_code", code = code),
        ));
    }

    if !images.is_empty() {
        row = row.child(step_image_count_badge(images.len(), env));
    }

    let row = attach_disclosure_toggle(
        row.child(render_rotating_chevron(
            SharedString::from(format!("{id}-cmd-chevron")),
            disclosure.open,
            px(12.0),
            env.theme.fg_muted,
        )),
        DisclosureKind::ToolStep,
        id.clone(),
        env.ctx.on_toggle_disclosure.as_ref(),
    );

    wrap_tool_step_reveal(
        row,
        id,
        "cmd-reveal",
        "cmd",
        disclosure,
        &io,
        || images.iter().map(ImageGalleryItem::from_blob_ref).collect(),
        env,
        pending_images,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_read_step(
    id: &SharedString,
    path: &SharedString,
    display_name: &SharedString,
    line_hint: Option<&SharedString>,
    icon: FileIconId,
    status: ToolCallStatus,
    env: &StepEnv<'_, '_>,
    pending_images: &mut Vec<ImageDecodeRequest>,
) -> AnyElement {
    let local_image = (!matches!(status, ToolCallStatus::Failed | ToolCallStatus::Cancelled))
        .then(|| {
            resolve_local_image_gallery_item(
                path.as_ref(),
                env.ctx.workspace_root,
                Some(display_name.clone()),
            )
        })
        .flatten();

    let mut row = h_stack(6.0)
        .min_h(px(24.0))
        .child(step_verb_el(tr!(env.cx, "chat.analyzed_file"), env))
        .child(FileIcon::new(icon).size(px(env.typo.file_icon)))
        .child(step_target_el(display_name.clone(), env));

    if let Some(hint) = line_hint {
        row = row.child(shrink0_text(
            env.typo.detail,
            env.theme.fg_muted,
            hint.clone(),
        ));
    }

    if let Some(icon_el) = step_active_or_error_icon(id, "read-dots", status, env.theme) {
        row = row.child(icon_el);
    } else if local_image.is_some() {
        row = row.child(
            Icon::new(IconName::Image)
                .size(px(11.5))
                .color(env.theme.fg_muted),
        );
    }

    if let Some(image_item) = local_image {
        v_flex()
            .w_full()
            .child(row)
            .child(div().w_full().pt(px(4.0)).pl(px(12.0)).child(
                render_image_thumbnail_strip_with_epoch(
                    &format!("{id}-local"),
                    &[image_item],
                    88.0,
                    env.ctx.local_media_epoch,
                    pending_images,
                    env.ctx.on_open_image.as_ref(),
                    env.ctx.on_image_context_menu.as_ref(),
                    env.cx,
                ),
            ))
            .into_any_element()
    } else {
        row.into_any_element()
    }
}

fn render_edit_step(
    id: &SharedString,
    summary: &FileDiffSummary,
    status: ToolCallStatus,
    env: &StepEnv<'_, '_>,
    pending_highlights: &mut Vec<HighlightRequest>,
) -> AnyElement {
    let disclosure = env
        .ctx
        .disclosures
        .kind_state(DisclosureKind::ToolStep, id.as_ref());
    let row_group = SharedString::from(format!("{id}-edit-hover-group"));
    let can_open = summary.change_type != ToolDiffChangeType::Deleted;

    let verb = match summary.change_type {
        ToolDiffChangeType::Added => tr!(env.cx, "chat.created_file"),
        ToolDiffChangeType::Deleted => tr!(env.cx, "chat.deleted_file"),
        ToolDiffChangeType::Edited => tr!(env.cx, "chat.edited_file"),
    };

    let mut file_icon = FileIcon::new(summary.icon).size(px(env.typo.file_icon));

    if !can_open {
        file_icon = file_icon.opacity(0.65);
    }

    let trailing: AnyElement =
        if matches!(status, ToolCallStatus::Pending | ToolCallStatus::InProgress) {
            DotPulseSpinner::new(SharedString::from(format!("{id}-edit-dots")))
                .size(px(12.0))
                .color(env.theme.fg_muted)
                .into_any_element()
        } else {
            render_rotating_chevron(
                SharedString::from(format!("{id}-edit-chevron")),
                disclosure.open,
                px(12.0),
                env.theme.fg_muted,
            )
            .into_any_element()
        };

    let left = h_stack(6.0)
        .min_w_0()
        .flex_1()
        .child(step_verb_el(verb, env))
        .child(file_icon)
        .child(step_target_el(summary.display_name.clone(), env))
        .child(render_diff_stat_counts(
            summary.added,
            summary.deleted,
            px(env.typo.detail),
            env.cx.diff_theme(),
        ))
        .child(trailing);

    let quick_actions = render_diff_quick_actions(
        id,
        row_group.clone(),
        disclosure.open,
        can_open,
        summary,
        "open-file",
        "diff-open",
        "reveal-file",
        "diff-reveal",
        env.ctx.on_copy_output.as_ref(),
        env.ctx.on_open_file.as_ref(),
        env.ctx.on_reveal_file.as_ref(),
        env.theme,
        env.cx,
    );

    let row = attach_disclosure_toggle(
        h_between()
            .id(SharedString::from(format!("{id}-edit-row")))
            .group(row_group)
            .gap(px(8.0))
            .w_full()
            .min_h(px(24.0))
            .cursor_pointer()
            .child(left)
            .child(quick_actions),
        DisclosureKind::ToolStep,
        id.clone(),
        env.ctx.on_toggle_disclosure.as_ref(),
    );

    let mut col = v_flex().w_full().child(row);

    if disclosure.mounted {
        let diff_toggle_key = diff_body_toggle_key(id.as_ref());

        let diff_ctx = DiffCardRenderContext {
            card_key: id.clone(),
            expanded_all: env
                .ctx
                .markdown_view_toggles
                .is_some_and(|set| set.contains(&diff_toggle_key)),
            on_toggle_expand_all: env.ctx.on_toggle_markdown_view.as_ref().map(Rc::clone),
        };

        let body =
            div().w_full().pt(px(4.0)).child(
                inset_card(8.0, env.theme.border_subtle, env.theme.bg_code).child(
                    render_diff_card(summary, &diff_ctx, pending_highlights, env.cx),
                ),
            );

        let reveal_selector = id.clone();

        col = col.child(disclosure_reveal_box(
            move || format!("tool-step-reveal:{reveal_selector}"),
            format!("{id}-edit-reveal"),
            disclosure,
            body,
        ));
    }

    col.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_generic_tool_step(
    id: &SharedString,
    ty: ToolCallType,
    label: &SharedString,
    status: ToolCallStatus,
    io: ToolIoSpec<'_>,
    images: &[BlobRef],
    local_image_paths: &[SharedString],
    env: &StepEnv<'_, '_>,
    pending_images: &mut Vec<ImageDecodeRequest>,
) -> AnyElement {
    let gallery_items: Vec<ImageGalleryItem> = if !images.is_empty() {
        images.iter().map(ImageGalleryItem::from_blob_ref).collect()
    } else if matches!(status, ToolCallStatus::Failed | ToolCallStatus::Cancelled) {
        Vec::new()
    } else {
        local_image_paths
            .iter()
            .filter_map(|path| {
                resolve_local_image_gallery_item(path.as_ref(), env.ctx.workspace_root, None)
            })
            .collect()
    };

    let has_detail = io.input.is_some() || io.output.is_some() || !gallery_items.is_empty();

    let disclosure = if has_detail {
        env.ctx
            .disclosures
            .kind_state(DisclosureKind::ToolStep, id.as_ref())
    } else {
        DisclosureState::default()
    };

    let verb = match ty {
        ToolCallType::Read => tr!(env.cx, "chat.analyzed_file"),
        ToolCallType::Search => tr!(env.cx, "chat.searched"),
        ToolCallType::Fetch => tr!(env.cx, "chat.fetched"),
        _ => tr!(env.cx, "chat.called_tool"),
    };

    let mut row = h_stack(6.0)
        .id(SharedString::from(format!("{id}-gen-row")))
        .min_h(px(24.0))
        .child(step_verb_el(verb, env))
        .child(step_target_el(label.clone(), env));

    if let Some(icon_el) = step_active_or_error_icon(id, "tool-dots", status, env.theme) {
        row = row.child(icon_el);
    } else if has_detail {
        if !gallery_items.is_empty() {
            row = row.child(step_image_count_badge(gallery_items.len(), env));
        }

        row = attach_disclosure_toggle(
            row.cursor_pointer().child(render_rotating_chevron(
                SharedString::from(format!("{id}-gen-chevron")),
                disclosure.open,
                px(12.0),
                env.theme.fg_muted,
            )),
            DisclosureKind::ToolStep,
            id.clone(),
            env.ctx.on_toggle_disclosure.as_ref(),
        );
    }

    wrap_tool_step_reveal(
        row,
        id,
        "gen-reveal",
        "gen",
        disclosure,
        &io,
        || gallery_items,
        env,
        pending_images,
    )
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
    env: &StepEnv<'_, '_>,
) -> AnyElement {
    let hover_bg = env.theme.bg_control_hover;

    let mut copy_btn = h_stack(4.0)
        .id(button_id)
        .min_h(px(20.0))
        .px(px(6.0))
        .py(px(2.0))
        .rounded(px(5.0))
        .text_size(px(env.typo.meta))
        .text_color(env.theme.fg_muted)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .child(
            Icon::new(IconName::Copy)
                .size(px(env.typo.meta))
                .color(env.theme.fg_muted),
        )
        .child(tr!(env.cx, "chat.copy"));

    if let Some(on_copy) = env.ctx.on_copy_output.as_ref().map(Rc::clone) {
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
fn append_io_section(
    card: Div,
    btn_id: SharedString,
    label: Option<SharedString>,
    top_border: bool,
    raw_text: &SharedString,
    preformatted: Option<&SharedString>,
    fallback_fmt: fn(&SharedString) -> SharedString,
    text_color: Hsla,
    env: &StepEnv<'_, '_>,
) -> Div {
    let display = preformatted
        .cloned()
        .unwrap_or_else(|| fallback_fmt(raw_text));
    let copy_btn = render_io_copy_button(btn_id, raw_text.clone(), env);

    let mut header = div()
        .flex()
        .items_center()
        .min_h(px(26.0))
        .px(px(10.0))
        .py(px(3.0))
        .border_b_1()
        .border_color(env.theme.border_subtle);

    if top_border {
        header = header.border_t_1();
    }

    header = match label {
        Some(title) => header
            .justify_between()
            .child(
                text_el(env.typo.meta, env.theme.fg_muted, title).font_weight(FontWeight::MEDIUM),
            )
            .child(copy_btn),
        None => header.justify_end().child(copy_btn),
    };

    card.child(header).child(
        div()
            .w_full()
            .px(px(10.0))
            .py(px(8.0))
            .font_family(env.theme.mono_font_family.clone())
            .text_size(px(env.typo.io_code))
            .line_height(px(env.typo.io_line_height))
            .text_color(text_color)
            .child(render_selectable_mono_text(display, env.ctx)),
    )
}

fn render_tool_io_box(
    id: &SharedString,
    io: &ToolIoSpec<'_>,
    show_no_output_placeholder: bool,
    env: &StepEnv<'_, '_>,
) -> AnyElement {
    let mut card = inset_card(8.0, env.theme.border_subtle, env.theme.bg_code);

    if let Some(input_text) = io.input {
        card = append_io_section(
            card,
            SharedString::from(format!("{id}-in-copy")),
            Some(io.input_label.clone()),
            false,
            input_text,
            io.input_display,
            format_tool_input_display,
            env.theme.fg_primary,
            env,
        );
    }

    if let Some(output_text) = io.output {
        card = append_io_section(
            card,
            SharedString::from(format!("{id}-out-copy")),
            io.input.is_some().then(|| tr!(env.cx, "chat.output_label")),
            io.input.is_some(),
            output_text,
            io.output_display,
            format_command_output_display,
            env.theme.fg_secondary,
            env,
        );
    } else if io.input.is_none() || show_no_output_placeholder {
        let mut placeholder = text_el(
            env.typo.detail,
            env.theme.fg_muted,
            tr!(env.cx, "chat.no_output"),
        )
        .w_full()
        .px(px(10.0))
        .py(px(8.0));

        if io.input.is_some() {
            placeholder = placeholder
                .border_t_1()
                .border_color(env.theme.border_subtle);
        }

        card = card.child(placeholder);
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

    #[test]
    fn work_group_typography_scales_proportionally_and_respects_floors() {
        for (input, expected) in [
            (
                TRANSCRIPT_FONT_SIZE_DEFAULT,
                [14.0, 13.5, 13.0, 12.5, 12.0, 14.5],
            ),
            (TRANSCRIPT_FONT_SIZE_MIN, [10.0, 10.0, 9.5, 9.5, 9.0, 12.0]),
            (
                TRANSCRIPT_FONT_SIZE_MAX,
                [24.0, 23.5, 23.0, 22.5, 22.0, 24.5],
            ),
        ] {
            let theme = Theme::default_light()
                .with_typography(TypographyScale::new(CHAT_FONT_SIZE_DEFAULT, input));
            let t = WorkGroupTypography::from_theme(&theme);
            let actual = [t.primary, t.step, t.detail, t.io_code, t.meta, t.file_icon];

            for (a, e) in actual.into_iter().zip(expected) {
                assert!((a - e).abs() < f32::EPSILON, "got {a}, expected {e}");
            }
        }
    }
}
