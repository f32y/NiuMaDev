//! Semantic work-group construction, step categorization, and tool summary builders.

use std::hash::Hash;

use gpui::SharedString;
use nmd_base::format::{collapse_whitespace, truncate_chars_plain};
use nmd_base::path::short_display_path as protocol_short_display_path;
use nmd_chat_core::{extract_focus_label, extract_thought_headline, is_internal_progress_tool};
use nmd_protocol::chat::{
    BlobRef, HtmlRenderRef, PlanStep, ThoughtItem, ToolCallItem, ToolCallStatus, ToolCallType,
    TranscriptItem, TurnOutcome, extract_html_render_ref_from_tool_output,
    is_builtin_html_render_tool_name,
};
use nmd_ui::FileIconId;
use rustc_hash::{FxHashMap, FxHashSet};

use super::rows::{
    PreparedRow, SemanticWorkGroup, WorkGroupRow, WorkGroupViewedImage, WorkGroupViewedImageSource,
    WorkStep,
};
use super::{
    CachedRow, PrevRowsByKey, fingerprint_of, hash_plan_steps, hash_versioned_slice, reuse_or_build,
};
use crate::diff_stats::{compute_tool_diff_summary, short_display_path};
use crate::image_cache::is_previewable_image_path;
use crate::work_group::{format_command_output_display, format_tool_input_display};

const IMAGE_VIEW_TOOL_NAMES: &[&str] = &[
    "view_image",
    "read_image",
    "read_file",
    "read",
    "view_file",
    "read_media",
];

fn is_active_tool_status(status: ToolCallStatus) -> bool {
    matches!(status, ToolCallStatus::Pending | ToolCallStatus::InProgress)
}

fn is_failed_or_cancelled(status: ToolCallStatus) -> bool {
    matches!(status, ToolCallStatus::Failed | ToolCallStatus::Cancelled)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_or_reuse_work_group(
    slice: &[TranscriptItem],
    versions: Option<&[u64]>,
    turn: u32,
    next_item_ts: Option<u64>,
    is_active_tail: bool,
    waiting_approval: bool,
    outcome: Option<TurnOutcome>,
    plan_completed: usize,
    plan_total: usize,
    plan_steps: &[PlanStep],
    active_plan_step: Option<&str>,
    prev_by_key: &PrevRowsByKey,
) -> CachedRow {
    let first_id = slice.first().map_or("empty", |item| item.id().as_str());
    let key = SharedString::from(format!("work-{turn}-{first_id}"));

    let fp = fingerprint_of(|hasher| {
        turn.hash(hasher);
        next_item_ts.hash(hasher);
        is_active_tail.hash(hasher);
        waiting_approval.hash(hasher);
        outcome.map(|status| status as u8).hash(hasher);
        plan_completed.hash(hasher);
        plan_total.hash(hasher);
        plan_steps.len().hash(hasher);
        hash_plan_steps(plan_steps, hasher);
        active_plan_step.hash(hasher);
        slice.len().hash(hasher);

        hash_versioned_slice(hasher, versions, |h| {
            for item in slice {
                match item {
                    TranscriptItem::Thought(thought) => {
                        1u8.hash(h);
                        thought.id.hash(h);
                        thought.text.hash(h);
                        thought.streaming.hash(h);
                        thought.created_at_ms.hash(h);
                    }
                    TranscriptItem::ToolCall(tool) => {
                        2u8.hash(h);
                        tool.id.hash(h);
                        tool.title.hash(h);
                        tool.name.hash(h);
                        tool.tool_type.hash(h);

                        if let Some(images) = &tool.images {
                            images.len().hash(h);
                            for blob in images {
                                blob.blob_id.hash(h);
                            }
                        }

                        if let Some(render) = &tool.html_render {
                            1u8.hash(h);
                            render.render_id.hash(h);
                            render.title.hash(h);
                            render.height.hash(h);
                            render.byte_length.hash(h);
                        } else {
                            0u8.hash(h);
                        }

                        tool.status.hash(h);
                        tool.exit_code.hash(h);
                        tool.input_text.hash(h);
                        tool.output_text.hash(h);
                        tool.locations.len().hash(h);

                        for loc in &tool.locations {
                            loc.path.hash(h);
                        }

                        tool.diffs.as_ref().map_or(0, Vec::len).hash(h);
                        tool.created_at_ms.hash(h);
                    }
                    _ => {}
                }
            }
        });
    });

    reuse_or_build(key, fp, prev_by_key, |key| {
        let started_at_ms = slice.first().map_or(0, TranscriptItem::created_at_ms);
        let last_item_ts = slice
            .last()
            .map_or(started_at_ms, TranscriptItem::created_at_ms);

        let has_streaming_item = slice.iter().any(|item| match item {
            TranscriptItem::Thought(thought) => thought.streaming,
            TranscriptItem::ToolCall(tool) => is_active_tool_status(tool.status),
            _ => false,
        });
        let streaming = outcome.is_none() && (has_streaming_item || is_active_tail);
        let ended_at_ms =
            (!streaming).then(|| next_item_ts.unwrap_or(last_item_ts).max(started_at_ms));
        let focus_label = derive_focus_label(slice, streaming, active_plan_step);
        let semantic_groups = build_semantic_groups(key, slice);
        let viewed_images = collect_work_group_viewed_images(&semantic_groups);
        let html_renders = collect_work_group_html_renders(slice);

        PreparedRow::WorkGroup(WorkGroupRow {
            key: key.clone(),
            turn,
            streaming,
            waiting_approval: streaming && waiting_approval,
            outcome,
            started_at_ms,
            ended_at_ms,
            focus_label,
            semantic_groups,
            viewed_images,
            html_renders,
            plan_completed,
            plan_total,
            plan_steps: plan_steps.to_vec(),
        })
    })
}

fn derive_focus_label(
    slice: &[TranscriptItem],
    streaming: bool,
    active_plan_step: Option<&str>,
) -> SharedString {
    if !streaming {
        return SharedString::default();
    }

    let mut latest_active_tool: Option<&ToolCallItem> = None;
    let mut latest_thought: Option<&ThoughtItem> = None;

    for item in slice.iter().rev() {
        match item {
            TranscriptItem::ToolCall(tool) => {
                if tool.name.eq_ignore_ascii_case("update_focus") {
                    if let Some(label) = extract_focus_label(tool) {
                        return SharedString::from(label);
                    }
                    continue;
                }
                if is_internal_progress_tool(tool) {
                    continue;
                }

                if latest_active_tool.is_none() && is_active_tool_status(tool.status) {
                    latest_active_tool = Some(tool);
                }
            }
            TranscriptItem::Thought(thought) if latest_thought.is_none() => {
                latest_thought = Some(thought);
            }
            _ => {}
        }
    }

    let active_plan_step = active_plan_step
        .map(collapse_whitespace)
        .filter(|step| !step.is_empty());
    let thought_headline =
        latest_thought.and_then(|thought| extract_thought_headline(&thought.text));

    if let Some(tool) = latest_active_tool {
        let focus = thought_headline.or(active_plan_step).unwrap_or_else(|| {
            let verb = tool_verb_label(tool.tool_type);
            let label = compact_tool_label(tool);
            format!("{verb} {label}")
        });
        return SharedString::from(focus);
    }
    if let Some(step) = active_plan_step {
        return SharedString::from(step);
    }
    if let Some(headline) = thought_headline {
        return SharedString::from(headline);
    }

    SharedString::default()
}

fn tool_verb_label(ty: ToolCallType) -> &'static str {
    match ty {
        ToolCallType::Execute => "Ran",
        ToolCallType::Read => "Analyzed",
        ToolCallType::Edit => "Edited",
        ToolCallType::Delete => "Deleted",
        ToolCallType::Move => "Moved",
        ToolCallType::Search => "Searched",
        ToolCallType::Fetch => "Fetched",
        ToolCallType::Think => "Thought",
        ToolCallType::SwitchMode => "Switched",
        ToolCallType::Other => "Called",
    }
}

fn compact_tool_label(tool: &ToolCallItem) -> String {
    let title = collapse_whitespace(&tool.title);

    if !title.is_empty() {
        return truncate_chars_plain(&title, 120);
    }
    if let Some(loc) = tool.locations.first() {
        return protocol_short_display_path(&loc.path);
    }

    collapse_whitespace(&tool.name)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SemanticCategory {
    Explore,
    Edit,
    Think,
}

fn step_category(step: &WorkStep) -> SemanticCategory {
    match step {
        WorkStep::Thought { .. } => SemanticCategory::Think,
        WorkStep::Edit { .. } => SemanticCategory::Edit,
        WorkStep::Command { .. } | WorkStep::Read { .. } | WorkStep::GenericTool { .. } => {
            SemanticCategory::Explore
        }
    }
}

fn build_semantic_groups(group_key: &str, slice: &[TranscriptItem]) -> Vec<SemanticWorkGroup> {
    let mut flat_steps: Vec<WorkStep> = Vec::with_capacity(slice.len());

    for item in slice {
        match item {
            TranscriptItem::Thought(thought) => {
                if !thought.text.trim().is_empty() {
                    flat_steps.push(WorkStep::Thought {
                        id: SharedString::from(format!(
                            "{group_key}-thought-{}",
                            thought.id.as_str()
                        )),
                        item_id: thought.id.clone(),
                        text: SharedString::from(thought.text.trim().to_string()),
                    });
                }
            }
            TranscriptItem::ToolCall(tool) if !is_internal_progress_tool(tool) => {
                push_tool_steps(group_key, tool, &mut flat_steps);
            }
            _ => {}
        }
    }

    let mut groups: Vec<(SemanticCategory, Vec<WorkStep>)> = Vec::new();

    for step in flat_steps {
        let cat = step_category(&step);

        if let Some((last_cat, steps)) = groups.last_mut()
            && *last_cat == cat
        {
            steps.push(step);
        } else {
            groups.push((cat, vec![step]));
        }
    }

    groups
        .into_iter()
        .enumerate()
        .map(|(idx, (cat, steps))| {
            let summary = summarize_semantic_group(cat, &steps);
            SemanticWorkGroup {
                id: SharedString::from(format!("{group_key}-sg-{idx}")),
                summary: SharedString::from(summary),
                steps,
            }
        })
        .collect()
}

fn push_tool_steps(group_key: &str, tool: &ToolCallItem, out: &mut Vec<WorkStep>) {
    let base_id = format!("{group_key}-tool-{}", tool.id.as_str());

    if let Some(diffs) = &tool.diffs
        && !diffs.is_empty()
    {
        for (idx, diff) in diffs.iter().enumerate() {
            out.push(WorkStep::Edit {
                id: SharedString::from(format!("{base_id}-diff-{idx}")),
                summary: compute_tool_diff_summary(diff),
                status: tool.status,
            });
        }

        return;
    }

    let non_empty = |opt: &Option<String>| {
        opt.as_ref()
            .filter(|text| !text.trim().is_empty())
            .map(|text| SharedString::from(text.clone()))
    };

    let tool_images = tool.images.clone().unwrap_or_default();
    let tool_input = non_empty(&tool.input_text);
    let tool_output = non_empty(&tool.output_text);
    let tool_input_display = tool_input.as_ref().map(format_tool_input_display);
    let tool_output_display = tool_output.as_ref().map(format_command_output_display);

    match tool.tool_type {
        ToolCallType::Execute => {
            out.push(WorkStep::Command {
                id: SharedString::from(base_id),
                summary: SharedString::from(compact_tool_label(tool)),
                status: tool.status,
                exit_code: tool.exit_code,
                input: tool_input,
                input_display: tool_input_display,
                output: tool_output,
                output_display: tool_output_display,
                images: tool_images,
            });
        }
        ToolCallType::Read if !tool.locations.is_empty() && tool_images.is_empty() => {
            for (idx, loc) in tool.locations.iter().enumerate() {
                out.push(WorkStep::Read {
                    id: SharedString::from(format!("{base_id}-read-{idx}")),
                    path: SharedString::from(loc.path.clone()),
                    display_name: short_display_path(&loc.path),
                    line_hint: loc.line.map(|line| SharedString::from(format!("#L{line}"))),
                    icon: FileIconId::from_file_path(&loc.path),
                    status: tool.status,
                });
            }
        }
        _ => {
            let local_image_paths = if tool_images.is_empty() {
                extract_tool_local_image_paths(tool)
            } else {
                Vec::new()
            };

            out.push(WorkStep::GenericTool {
                id: SharedString::from(base_id),
                ty: tool.tool_type,
                label: SharedString::from(compact_tool_label(tool)),
                status: tool.status,
                input: tool_input,
                input_display: tool_input_display,
                output: tool_output,
                output_display: tool_output_display,
                images: tool_images,
                local_image_paths,
            });
        }
    }
}

fn extract_tool_local_image_paths(tool: &ToolCallItem) -> Vec<SharedString> {
    let is_image_viewer = tool.tool_type == ToolCallType::Read
        || IMAGE_VIEW_TOOL_NAMES
            .iter()
            .any(|name| tool.name.eq_ignore_ascii_case(name));

    if !is_image_viewer {
        return Vec::new();
    }

    let mut seen = FxHashSet::default();
    let mut paths = Vec::new();

    for loc in &tool.locations {
        if is_previewable_image_path(&loc.path) && seen.insert(loc.path.as_str()) {
            paths.push(SharedString::from(loc.path.clone()));
        }
    }

    paths
}

fn push_local_viewed_image(
    out: &mut Vec<WorkGroupViewedImage>,
    path_index: &mut FxHashMap<SharedString, usize>,
    path: &SharedString,
    display_name: SharedString,
    pending: bool,
) {
    if !is_previewable_image_path(path.as_ref()) {
        return;
    }

    if let Some(&existing_idx) = path_index.get(path) {
        out[existing_idx].pending &= pending;
    } else {
        let idx = out.len();
        path_index.insert(path.clone(), idx);

        out.push(WorkGroupViewedImage {
            source: WorkGroupViewedImageSource::LocalPath {
                path: path.clone(),
                display_name,
            },
            pending,
        });
    }
}

fn push_blob_viewed_images(
    out: &mut Vec<WorkGroupViewedImage>,
    seen_blobs: &mut FxHashSet<String>,
    images: &[BlobRef],
) {
    for blob in images {
        if seen_blobs.insert(blob.blob_id.as_str().to_string()) {
            out.push(WorkGroupViewedImage {
                source: WorkGroupViewedImageSource::Blob(blob.clone()),
                pending: false,
            });
        }
    }
}

fn collect_work_group_viewed_images(groups: &[SemanticWorkGroup]) -> Vec<WorkGroupViewedImage> {
    let mut out: Vec<WorkGroupViewedImage> = Vec::new();
    let mut seen_blobs: FxHashSet<String> = FxHashSet::default();
    let mut path_index: FxHashMap<SharedString, usize> = FxHashMap::default();

    for group in groups {
        for step in &group.steps {
            match step {
                WorkStep::Command { images, status, .. } if !is_failed_or_cancelled(*status) => {
                    push_blob_viewed_images(&mut out, &mut seen_blobs, images);
                }
                WorkStep::Read {
                    path,
                    display_name,
                    status,
                    ..
                } if !is_failed_or_cancelled(*status) => {
                    push_local_viewed_image(
                        &mut out,
                        &mut path_index,
                        path,
                        display_name.clone(),
                        is_active_tool_status(*status),
                    );
                }
                WorkStep::GenericTool {
                    images,
                    local_image_paths,
                    status,
                    ..
                } if !is_failed_or_cancelled(*status) => {
                    push_blob_viewed_images(&mut out, &mut seen_blobs, images);
                    let pending = is_active_tool_status(*status);

                    for path in local_image_paths {
                        push_local_viewed_image(
                            &mut out,
                            &mut path_index,
                            path,
                            short_display_path(path.as_ref()),
                            pending,
                        );
                    }
                }
                _ => {}
            }
        }
    }

    out
}

fn collect_work_group_html_renders(slice: &[TranscriptItem]) -> Vec<HtmlRenderRef> {
    let mut out: Vec<HtmlRenderRef> = Vec::new();

    for item in slice {
        let TranscriptItem::ToolCall(tool) = item else {
            continue;
        };
        if is_failed_or_cancelled(tool.status) {
            continue;
        }

        let resolved = tool.html_render.clone().or_else(|| {
            if tool.status == ToolCallStatus::Completed
                && is_builtin_html_render_tool_name(&tool.name)
            {
                tool.output_text
                    .as_deref()
                    .and_then(extract_html_render_ref_from_tool_output)
            } else {
                None
            }
        });

        if let Some(render) = resolved
            && !out
                .iter()
                .any(|existing| existing.render_id == render.render_id)
        {
            out.push(render);
        }
    }

    out
}

fn plural_count(count: usize, prefix: &str, singular: &str, plural: &str) -> String {
    let noun = if count == 1 { singular } else { plural };

    if prefix.is_empty() {
        format!("{count} {noun}")
    } else {
        format!("{prefix} {count} {noun}")
    }
}

fn summarize_semantic_group(category: SemanticCategory, steps: &[WorkStep]) -> String {
    match category {
        SemanticCategory::Think => {
            if steps.len() == 1 {
                "Thought process".to_string()
            } else {
                format!("{} reasoning notes", steps.len())
            }
        }
        SemanticCategory::Edit => plural_count(steps.len(), "Edited", "file", "files"),
        SemanticCategory::Explore => {
            let (mut reads, mut commands, mut others) = (0usize, 0usize, 0usize);

            for step in steps {
                match step {
                    WorkStep::Read { .. } => reads += 1,
                    WorkStep::Command { .. } => commands += 1,
                    _ => others += 1,
                }
            }

            let mut parts = Vec::new();

            if reads > 0 {
                parts.push(plural_count(reads, "Analyzed", "file", "files"));
            }
            if commands > 0 {
                parts.push(plural_count(commands, "ran", "command", "commands"));
            }
            if others > 0 {
                parts.push(plural_count(others, "", "tool step", "tool steps"));
            }

            if parts.is_empty() {
                "Explored workspace".to_string()
            } else {
                let mut joined = parts.join(", ");
                if let Some(first) = joined.get_mut(0..1) {
                    first.make_ascii_uppercase();
                }
                joined
            }
        }
    }
}
