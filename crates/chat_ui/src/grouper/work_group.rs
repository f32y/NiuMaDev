//! Semantic work-group construction, step categorization, and tool summary builders.

use std::hash::Hash;

use gpui::SharedString;
use nmd_base::format::collapse_whitespace;
use nmd_chat_core::legacy_compat::is_legacy_image_viewer_tool_name;
use nmd_chat_core::{
    WorkGroupStepKind, WorkGroupStepMeta, compact_tool_label, effective_tool_type,
    extract_focus_label, extract_thought_headline, is_internal_progress_tool,
    normalize_focus_label_text, summarize_work_group, tool_verb_label,
};
use nmd_protocol::chat::{
    BlobRef, HtmlRenderRef, PlanStep, ThoughtItem, ToolCallItem, ToolCallStatus, ToolCallType,
    TranscriptItem, TurnOutcome, extract_html_render_ref_from_tool_output,
    is_builtin_html_render_tool_name,
};
use nmd_ui::FileIconId;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::diff_stats::{compute_tool_diff_summary, short_display_path};
use crate::grouper::rows::{
    PreparedRow, SemanticWorkGroup, WorkGroupRow, WorkGroupViewedImage, WorkGroupViewedImageSource,
    WorkStep,
};
use crate::grouper::{
    CachedRow, PrevRowsByKey, fingerprint_of, hash_plan_steps, hash_versioned_slice, reuse_or_build,
};
use crate::image_cache::is_previewable_image_path;
use crate::work_group::{format_command_output_display, format_tool_input_display};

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
    turn_focus: Option<&str>,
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
        turn_focus.hash(hasher);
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
                        tool.input_summary.hash(h);
                        tool.is_internal_progress.hash(h);
                        tool.focus_label.hash(h);
                        tool.local_image_paths.hash(h);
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
            TranscriptItem::ToolCall(tool) => tool.status.is_active(),
            _ => false,
        });
        let streaming = outcome.is_none() && (has_streaming_item || is_active_tail);
        let ended_at_ms =
            (!streaming).then(|| next_item_ts.unwrap_or(last_item_ts).max(started_at_ms));
        let focus_label = derive_focus_label(slice, streaming, active_plan_step, turn_focus);
        let semantic_groups = build_semantic_groups(key, slice);
        let viewed_images = collect_work_group_viewed_images(slice);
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
    turn_focus: Option<&str>,
) -> SharedString {
    if !streaming {
        return SharedString::default();
    }

    if let Some(live_focus) = turn_focus.and_then(normalize_focus_label_text) {
        return SharedString::from(live_focus);
    }

    let mut latest_active_tool: Option<&ToolCallItem> = None;
    let mut latest_thought: Option<&ThoughtItem> = None;

    for item in slice.iter().rev() {
        match item {
            TranscriptItem::ToolCall(tool) => {
                if is_internal_progress_tool(tool) {
                    if let Some(label) = extract_focus_label(tool) {
                        return SharedString::from(label);
                    }
                    continue;
                }

                if latest_active_tool.is_none() && tool.status.is_active() {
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
            let effective = effective_tool_type(tool.tool_type, &tool.title, Some(&tool.name));
            let verb = tool_verb_label(effective);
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
        .map(|(idx, (_, steps))| {
            let summary = summarize_semantic_group(&steps);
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

    let has_images = tool.images.as_deref().is_some_and(|imgs| !imgs.is_empty());

    // Return before cloning or formatting input/output previews because non-image `Read` steps
    // render only file paths, line hints, and status.
    if tool.tool_type == ToolCallType::Read && !tool.locations.is_empty() && !has_images {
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
    if let Some(normalized) = tool
        .local_image_paths
        .as_deref()
        .filter(|list| !list.is_empty())
    {
        let mut seen = FxHashSet::default();
        let mut paths = Vec::new();

        for path in normalized {
            if is_previewable_image_path(path) && seen.insert(path.as_str()) {
                paths.push(SharedString::from(path.clone()));
            }
        }

        return paths;
    }

    let is_image_viewer =
        tool.tool_type == ToolCallType::Read || is_legacy_image_viewer_tool_name(&tool.name);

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

fn collect_work_group_viewed_images(slice: &[TranscriptItem]) -> Vec<WorkGroupViewedImage> {
    let mut out: Vec<WorkGroupViewedImage> = Vec::new();
    let mut seen_blobs: FxHashSet<String> = FxHashSet::default();
    let mut path_index: FxHashMap<SharedString, usize> = FxHashMap::default();

    for item in slice {
        let TranscriptItem::ToolCall(tool) = item else {
            continue;
        };

        if is_internal_progress_tool(tool) || tool.status.is_failed() {
            continue;
        }

        if let Some(images) = tool.images.as_deref().filter(|list| !list.is_empty()) {
            push_blob_viewed_images(&mut out, &mut seen_blobs, images);
            continue;
        }

        let pending = tool.status.is_active();

        for path in extract_tool_local_image_paths(tool) {
            push_local_viewed_image(
                &mut out,
                &mut path_index,
                &path,
                short_display_path(path.as_ref()),
                pending,
            );
        }

        if tool.tool_type == ToolCallType::Read {
            for loc in &tool.locations {
                let path = SharedString::from(loc.path.clone());

                push_local_viewed_image(
                    &mut out,
                    &mut path_index,
                    &path,
                    short_display_path(&loc.path),
                    pending,
                );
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
        if tool.status.is_failed() {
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

fn summarize_semantic_group(steps: &[WorkStep]) -> String {
    let metas: Vec<WorkGroupStepMeta> = steps
        .iter()
        .map(|step| match step {
            WorkStep::Thought { .. } => WorkGroupStepMeta::thought(false),
            WorkStep::Edit { summary, .. } => WorkGroupStepMeta::new(
                WorkGroupStepKind::Edit,
                1,
                Some(summary.display_name.to_string()),
                false,
            ),
            WorkStep::Read { .. } => {
                WorkGroupStepMeta::new(WorkGroupStepKind::Read, 1, None, false)
            }
            WorkStep::Command { .. } => {
                WorkGroupStepMeta::new(WorkGroupStepKind::Execute, 1, None, false)
            }
            WorkStep::GenericTool { ty, .. } => {
                WorkGroupStepMeta::new(WorkGroupStepKind::from_tool_type(*ty), 1, None, false)
            }
        })
        .collect();

    summarize_work_group(&metas, false)
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{ToolCallId, TranscriptItemId};
    use nmd_protocol::chat::{ToolCallItem, ToolCallStatus, ToolCallType, TranscriptItem};

    use super::{derive_focus_label, extract_tool_local_image_paths};

    fn make_tool(name: &str) -> ToolCallItem {
        ToolCallItem {
            id: TranscriptItemId::from("tc-1"),
            turn: 1,
            tool_call_id: ToolCallId::from("call-1"),
            name: name.to_string(),
            title: name.to_string(),
            tool_type: ToolCallType::Other,
            status: ToolCallStatus::Completed,
            locations: Vec::new(),
            diffs: None,
            images: None,
            html_render: None,
            input_text: None,
            output_text: None,
            exit_code: None,
            input_summary: None,
            local_image_paths: None,
            mcp_target: None,
            is_internal_progress: false,
            focus_label: None,
            created_at_ms: 1,
        }
    }

    #[test]
    fn normalized_local_image_paths_and_turn_focus_take_precedence() {
        let mut tool = make_tool("custom_mcp_viewer");

        tool.local_image_paths = Some(vec![
            "/tmp/chart.png".to_string(),
            "/tmp/notes.txt".to_string(),
            "/tmp/chart.png".to_string(),
        ]);

        let paths = extract_tool_local_image_paths(&tool);
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].as_ref(), "/tmp/chart.png");

        let mut progress = make_tool("custom_progress");
        progress.is_internal_progress = true;
        progress.focus_label = Some("Scanning repository".to_string());
        let mut steps = make_tool("update_steps");
        steps.is_internal_progress = true;
        let items = vec![
            TranscriptItem::ToolCall(Box::new(progress)),
            TranscriptItem::ToolCall(Box::new(steps)),
        ];

        assert_eq!(
            derive_focus_label(&items, true, None, None).as_ref(),
            "Scanning repository"
        );
        assert_eq!(
            derive_focus_label(&items, true, None, Some("Live focus override")).as_ref(),
            "Live focus override"
        );
    }

    #[test]
    fn read_tool_collects_normalized_local_image_paths_alongside_locations_and_uses_input_summary()
    {
        use nmd_protocol::chat::ToolLocation;

        use super::{
            WorkGroupViewedImageSource, WorkStep, build_semantic_groups,
            collect_work_group_viewed_images,
        };

        let mut read_tool = make_tool("read_file");
        read_tool.tool_type = ToolCallType::Read;
        read_tool.locations = vec![ToolLocation {
            path: "/tmp/details.txt".to_string(),
            line: None,
        }];
        read_tool.local_image_paths = Some(vec!["/tmp/chart.png".to_string()]);

        let mut search_tool = make_tool("search");
        search_tool.tool_type = ToolCallType::Search;
        search_tool.input_summary = Some("AuthService".to_string());

        let slice = vec![
            TranscriptItem::ToolCall(Box::new(read_tool)),
            TranscriptItem::ToolCall(Box::new(search_tool)),
        ];

        let viewed = collect_work_group_viewed_images(&slice);
        assert_eq!(viewed.len(), 1);
        assert!(matches!(
            &viewed[0].source,
            WorkGroupViewedImageSource::LocalPath { path, .. } if path.as_ref() == "/tmp/chart.png"
        ));

        let groups = build_semantic_groups("wg-1", &slice);

        let generic_label = groups
            .iter()
            .flat_map(|group| group.steps.iter())
            .find_map(|step| match step {
                WorkStep::GenericTool { label, .. } => Some(label.as_ref()),
                _ => None,
            });
        assert_eq!(generic_label, Some("AuthService"));
    }
}
