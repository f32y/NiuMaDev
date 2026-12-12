//! Semantic work-group construction, step categorization, and tool summary builders.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use gpui::SharedString;
use nmd_protocol::chat::{
    PlanStep, ThoughtItem, ToolCallItem, ToolCallKind, ToolCallStatus, TranscriptItem, TurnOutcome,
};
use nmd_protocol::path::short_display_path as protocol_short_display_path;
use rustc_hash::FxHashSet;

use super::rows::{PreparedRow, SemanticWorkGroup, WorkGroupRow, WorkStep};
use super::{CachedRow, PrevRowsByKey, reuse_or_build};
use crate::diff_stats::{FileExtBadge, compute_tool_diff_summary, short_display_path};
use crate::image_cache::is_previewable_image_path;

const IMAGE_VIEW_TOOL_NAMES: &[&str] = &[
    "view_image",
    "read_image",
    "read_file",
    "read",
    "view_file",
    "read_media",
];

#[allow(clippy::too_many_arguments)]
pub(super) fn build_or_reuse_work_group(
    slice: &[TranscriptItem],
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

    let mut hasher = DefaultHasher::new();

    turn.hash(&mut hasher);
    next_item_ts.hash(&mut hasher);
    is_active_tail.hash(&mut hasher);
    waiting_approval.hash(&mut hasher);
    outcome.map(|status| status as u8).hash(&mut hasher);
    plan_completed.hash(&mut hasher);
    plan_total.hash(&mut hasher);
    plan_steps.len().hash(&mut hasher);

    for step in plan_steps {
        step.content.hash(&mut hasher);
        step.status.hash(&mut hasher);
        step.priority.hash(&mut hasher);
    }

    active_plan_step.hash(&mut hasher);
    slice.len().hash(&mut hasher);

    for item in slice {
        match item {
            TranscriptItem::Thought(thought) => {
                1u8.hash(&mut hasher);
                thought.id.hash(&mut hasher);
                thought.text.hash(&mut hasher);
                thought.streaming.hash(&mut hasher);
                thought.created_at_ms.hash(&mut hasher);
            }
            TranscriptItem::ToolCall(tool) => {
                2u8.hash(&mut hasher);
                tool.id.hash(&mut hasher);
                tool.title.hash(&mut hasher);
                tool.name.hash(&mut hasher);
                tool.tool_kind.hash(&mut hasher);

                if let Some(images) = &tool.images {
                    images.len().hash(&mut hasher);

                    for blob in images {
                        blob.blob_id.hash(&mut hasher);
                    }
                }

                tool.status.hash(&mut hasher);
                tool.exit_code.hash(&mut hasher);
                tool.input_text.hash(&mut hasher);
                tool.output_text.hash(&mut hasher);
                tool.locations.len().hash(&mut hasher);

                for loc in &tool.locations {
                    loc.path.hash(&mut hasher);
                }

                tool.diffs.as_ref().map_or(0, Vec::len).hash(&mut hasher);
                tool.created_at_ms.hash(&mut hasher);
            }
            _ => {}
        }
    }

    reuse_or_build(key, hasher.finish(), prev_by_key, |key| {
        let started_at_ms = slice.first().map_or(0, TranscriptItem::created_at_ms);

        let last_item_ts = slice
            .last()
            .map_or(started_at_ms, TranscriptItem::created_at_ms);

        let has_streaming_item = slice.iter().any(|item| match item {
            TranscriptItem::Thought(thought) => thought.streaming,
            TranscriptItem::ToolCall(tool) => {
                matches!(
                    tool.status,
                    ToolCallStatus::Pending | ToolCallStatus::InProgress
                )
            }
            _ => false,
        });

        let streaming = outcome.is_none() && (has_streaming_item || is_active_tail);

        let ended_at_ms = if streaming {
            None
        } else {
            Some(next_item_ts.unwrap_or(last_item_ts).max(started_at_ms))
        };

        let focus_label = derive_focus_label(slice, streaming, active_plan_step);

        let semantic_groups = build_semantic_groups(key, slice);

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
            plan_completed,
            plan_total,
            plan_steps: plan_steps.to_vec(),
        })
    })
}

fn is_internal_progress_tool(tool: &ToolCallItem) -> bool {
    tool.name.eq_ignore_ascii_case("update_focus") || tool.name.eq_ignore_ascii_case("update_steps")
}

fn derive_focus_label(
    slice: &[TranscriptItem],
    streaming: bool,
    active_plan_step: Option<&str>,
) -> SharedString {
    let mut latest_focus_label: Option<String> = None;
    let mut latest_active_tool: Option<&ToolCallItem> = None;
    let mut latest_thought: Option<&ThoughtItem> = None;

    for item in slice.iter().rev() {
        match item {
            TranscriptItem::ToolCall(tool) => {
                if tool.name.eq_ignore_ascii_case("update_focus") {
                    if latest_focus_label.is_none() {
                        let text = tool.title.trim();

                        if !text.is_empty() && !text.eq_ignore_ascii_case("update_focus") {
                            latest_focus_label = Some(text.chars().take(120).collect());
                        }
                    }

                    continue;
                }

                if is_internal_progress_tool(tool) {
                    continue;
                }

                if latest_active_tool.is_none()
                    && matches!(
                        tool.status,
                        ToolCallStatus::Pending | ToolCallStatus::InProgress
                    )
                {
                    latest_active_tool = Some(tool);
                }
            }
            TranscriptItem::Thought(thought) if latest_thought.is_none() => {
                latest_thought = Some(thought);
            }
            _ => {}
        }
    }

    if !streaming {
        return SharedString::default();
    }

    if let Some(explicit_focus) = latest_focus_label {
        return SharedString::from(explicit_focus);
    }

    let thought_headline =
        latest_thought.and_then(|thought| extract_thought_headline(&thought.text));

    if let Some(tool) = latest_active_tool {
        let focus = thought_headline
            .or_else(|| active_plan_step.map(str::to_string))
            .unwrap_or_else(|| {
                let verb = tool_verb_label(tool.tool_kind);
                let label = compact_tool_label(tool);

                format!("{verb} {label}")
            });

        return SharedString::from(focus);
    }

    if let Some(step) = active_plan_step {
        return SharedString::from(step.to_string());
    }

    if let Some(headline) = thought_headline {
        return SharedString::from(headline);
    }

    SharedString::default()
}

fn extract_thought_headline(text: &str) -> Option<String> {
    for raw_line in text.lines() {
        let trimmed = raw_line.trim().trim_matches(['*', '#', '-', '`', ' ']);

        if trimmed.len() >= 4 {
            let clipped: String = trimmed.chars().take(72).collect();

            return Some(clipped);
        }
    }

    None
}

fn tool_verb_label(kind: ToolCallKind) -> &'static str {
    match kind {
        ToolCallKind::Execute => "Ran",
        ToolCallKind::Read => "Analyzed",
        ToolCallKind::Edit => "Edited",
        ToolCallKind::Delete => "Deleted",
        ToolCallKind::Move => "Moved",
        ToolCallKind::Search => "Searched",
        ToolCallKind::Fetch => "Fetched",
        ToolCallKind::Think => "Thought",
        ToolCallKind::SwitchMode => "Switched",
        ToolCallKind::Other => "Called",
    }
}

fn compact_tool_label(tool: &ToolCallItem) -> String {
    let title = tool.title.trim();

    if !title.is_empty() {
        return title.chars().take(120).collect();
    }

    if let Some(loc) = tool.locations.first() {
        return protocol_short_display_path(&loc.path);
    }

    tool.name.clone()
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

    let tool_images = tool.images.clone().unwrap_or_default();

    let tool_input = tool
        .input_text
        .as_ref()
        .filter(|text| !text.trim().is_empty())
        .map(|text| SharedString::from(text.clone()));

    let tool_output = tool
        .output_text
        .as_ref()
        .filter(|text| !text.trim().is_empty())
        .map(|text| SharedString::from(text.clone()));

    match tool.tool_kind {
        ToolCallKind::Execute => {
            out.push(WorkStep::Command {
                id: SharedString::from(base_id),
                summary: SharedString::from(compact_tool_label(tool)),
                status: tool.status,
                exit_code: tool.exit_code,
                input: tool_input,
                output: tool_output,
                images: tool_images,
            });
        }
        ToolCallKind::Read => {
            if tool.locations.is_empty() || !tool_images.is_empty() {
                out.push(WorkStep::GenericTool {
                    id: SharedString::from(base_id),
                    kind: tool.tool_kind,
                    label: SharedString::from(compact_tool_label(tool)),
                    status: tool.status,
                    input: tool_input,
                    output: tool_output,
                    images: tool_images,
                    local_image_paths: Vec::new(),
                });
            } else {
                for (idx, loc) in tool.locations.iter().enumerate() {
                    out.push(WorkStep::Read {
                        id: SharedString::from(format!("{base_id}-read-{idx}")),
                        path: SharedString::from(loc.path.clone()),
                        display_name: short_display_path(&loc.path),
                        line_hint: loc.line.map(|line| SharedString::from(format!("#L{line}"))),
                        badge: FileExtBadge::from_path(&loc.path),
                        status: tool.status,
                    });
                }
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
                kind: tool.tool_kind,
                label: SharedString::from(compact_tool_label(tool)),
                status: tool.status,
                input: tool_input,
                output: tool_output,
                images: tool_images,
                local_image_paths,
            });
        }
    }
}

fn extract_tool_local_image_paths(tool: &ToolCallItem) -> Vec<SharedString> {
    let is_image_viewer = tool.tool_kind == ToolCallKind::Read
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

fn summarize_semantic_group(category: SemanticCategory, steps: &[WorkStep]) -> String {
    match category {
        SemanticCategory::Think => {
            if steps.len() == 1 {
                "Thought process".to_string()
            } else {
                format!("{} reasoning notes", steps.len())
            }
        }
        SemanticCategory::Edit => {
            if steps.len() == 1 {
                "Edited 1 file".to_string()
            } else {
                format!("Edited {} files", steps.len())
            }
        }
        SemanticCategory::Explore => {
            let mut reads = 0usize;
            let mut commands = 0usize;
            let mut others = 0usize;

            for step in steps {
                match step {
                    WorkStep::Read { .. } => reads += 1,
                    WorkStep::Command { .. } => commands += 1,
                    _ => others += 1,
                }
            }

            let mut parts = Vec::new();

            if reads > 0 {
                parts.push(if reads == 1 {
                    "Analyzed 1 file".to_string()
                } else {
                    format!("Analyzed {reads} files")
                });
            }

            if commands > 0 {
                parts.push(if commands == 1 {
                    "ran 1 command".to_string()
                } else {
                    format!("ran {commands} commands")
                });
            }

            if others > 0 {
                parts.push(if others == 1 {
                    "1 tool step".to_string()
                } else {
                    format!("{others} tool steps")
                });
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
