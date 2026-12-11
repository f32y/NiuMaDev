use std::collections::HashMap;
use std::fmt::Write;
use std::iter::Copied;
use std::{mem, slice};

use imara_diff::{Algorithm, Diff, InternedInput, TokenSource};
use nmd_protocol::chat::{
    ArtifactItem, AssistantMessageItem, BackgroundTaskItem, NoticeItem, PrecomputedToolDiff,
    QuestionAnswerItem, SubagentItem, ThoughtItem, ToolCallItem, ToolCallKind, ToolCallStatus,
    ToolDiff, ToolDiffChangeKind, TranscriptItem, TurnStatusItem, UserMessageItem,
};

const MAX_DISPLAY_DIFF_LINES: usize = 800;
const DIFF_CONTEXT_LINES: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffLineKind {
    Context,
    Added,
    Deleted,
    Gap,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiffSummary {
    pub path: String,
    pub change_kind: ToolDiffChangeKind,
    pub added: u32,
    pub deleted: u32,
    pub truncated: bool,
    pub diff: ToolDiff,
}

#[derive(Clone, Debug, PartialEq)]
pub enum WorkStep {
    Thought(Box<ThoughtItem>),
    ToolCall(Box<ToolCallItem>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct WorkGroupRow {
    pub id: String,
    pub turn: u32,
    pub steps: Vec<WorkStep>,
    pub is_streaming: bool,
    pub completed_count: usize,
    pub failed_count: usize,
    pub active_preview: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnDiffRollup {
    pub id: String,
    pub turn: u32,
    pub files: Vec<FileDiffSummary>,
    pub total_added: u32,
    pub total_deleted: u32,
    pub partial: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum GroupedRow {
    User(Box<UserMessageItem>),
    Assistant(Box<AssistantMessageItem>),
    WorkGroup(WorkGroupRow),
    SingleThought(Box<ThoughtItem>),
    SingleToolCall(Box<ToolCallItem>),
    TurnDiffRollup(TurnDiffRollup),
    QuestionAnswer(Box<QuestionAnswerItem>),
    Notice(Box<NoticeItem>),
    TurnStatus(Box<TurnStatusItem>),
    SubagentGroup {
        id: String,
        turn: u32,
        items: Vec<SubagentItem>,
    },
    BackgroundTaskGroup {
        id: String,
        turn: u32,
        items: Vec<BackgroundTaskItem>,
    },
    Artifact(Box<ArtifactItem>),
    TurnDivider {
        id: String,
        turn: u32,
    },
}

/// Projects flat `TranscriptItem`s into render-ready grouped rows with per-turn diff rollups.
pub fn group_transcript(items: &[TranscriptItem], active_turn: Option<u32>) -> Vec<GroupedRow> {
    let mut rows = Vec::new();
    let mut work_buf: Vec<WorkStep> = Vec::new();
    let mut work_turn: Option<u32> = None;
    let mut work_focus: Option<String> = None;
    let mut subagent_buf: Vec<SubagentItem> = Vec::new();
    let mut subagent_turn: Option<u32> = None;
    let mut bgtask_buf: Vec<BackgroundTaskItem> = Vec::new();
    let mut bgtask_turn: Option<u32> = None;
    let mut turn_diffs: Vec<(String, ToolDiff)> = Vec::new();
    let mut current_turn: Option<u32> = None;
    let mut saw_turn_status = false;

    for item in items {
        let item_turn = item.turn();

        if let Some(prev_turn) = current_turn
            && prev_turn != item_turn
        {
            flush_work(&mut rows, &mut work_buf, &mut work_turn, &mut work_focus);
            flush_subagents(&mut rows, &mut subagent_buf, &mut subagent_turn);
            flush_bgtasks(&mut rows, &mut bgtask_buf, &mut bgtask_turn);

            if active_turn != Some(prev_turn) {
                flush_turn_diffs(&mut rows, prev_turn, &mut turn_diffs);

                if !saw_turn_status {
                    rows.push(GroupedRow::TurnDivider {
                        id: format!("turn-divider-{prev_turn}"),
                        turn: prev_turn,
                    });
                }
            } else {
                turn_diffs.clear();
            }

            saw_turn_status = false;
        }

        current_turn = Some(item_turn);

        match item {
            TranscriptItem::Thought(thought) => {
                flush_subagents(&mut rows, &mut subagent_buf, &mut subagent_turn);
                flush_bgtasks(&mut rows, &mut bgtask_buf, &mut bgtask_turn);

                if work_turn != Some(thought.turn) {
                    flush_work(&mut rows, &mut work_buf, &mut work_turn, &mut work_focus);
                }

                work_turn = Some(thought.turn);

                work_buf.push(WorkStep::Thought(thought.clone()));
            }
            TranscriptItem::ToolCall(tool) => {
                if is_internal_progress_tool(tool) {
                    if tool.name.eq_ignore_ascii_case("update_focus")
                        && let Some(label) = extract_focus_label(tool)
                    {
                        if work_turn != Some(tool.turn) {
                            flush_work(&mut rows, &mut work_buf, &mut work_turn, &mut work_focus);
                            work_turn = Some(tool.turn);
                        }

                        work_focus = Some(label);
                    }

                    continue;
                }

                flush_subagents(&mut rows, &mut subagent_buf, &mut subagent_turn);
                flush_bgtasks(&mut rows, &mut bgtask_buf, &mut bgtask_turn);

                if let Some(diffs) = &tool.diffs {
                    for diff in diffs {
                        turn_diffs.push((normalize_diff_key(&diff.path), diff.clone()));
                    }
                }

                if work_turn != Some(tool.turn) {
                    flush_work(&mut rows, &mut work_buf, &mut work_turn, &mut work_focus);
                }

                work_turn = Some(tool.turn);

                work_buf.push(WorkStep::ToolCall(tool.clone()));
            }
            TranscriptItem::Subagent(sub) => {
                flush_work(&mut rows, &mut work_buf, &mut work_turn, &mut work_focus);
                flush_bgtasks(&mut rows, &mut bgtask_buf, &mut bgtask_turn);

                if subagent_turn != Some(sub.summary.turn) {
                    flush_subagents(&mut rows, &mut subagent_buf, &mut subagent_turn);
                }

                subagent_turn = Some(sub.summary.turn);

                subagent_buf.push(sub.as_ref().clone());
            }
            TranscriptItem::BackgroundTask(task) => {
                flush_work(&mut rows, &mut work_buf, &mut work_turn, &mut work_focus);
                flush_subagents(&mut rows, &mut subagent_buf, &mut subagent_turn);

                if bgtask_turn != Some(task.turn) {
                    flush_bgtasks(&mut rows, &mut bgtask_buf, &mut bgtask_turn);
                }

                bgtask_turn = Some(task.turn);

                bgtask_buf.push(task.as_ref().clone());
            }
            TranscriptItem::UserMessage(user) => {
                flush_work(&mut rows, &mut work_buf, &mut work_turn, &mut work_focus);
                flush_subagents(&mut rows, &mut subagent_buf, &mut subagent_turn);
                flush_bgtasks(&mut rows, &mut bgtask_buf, &mut bgtask_turn);

                rows.push(GroupedRow::User(user.clone()));
            }
            TranscriptItem::AssistantMessage(msg) => {
                flush_work(&mut rows, &mut work_buf, &mut work_turn, &mut work_focus);
                flush_subagents(&mut rows, &mut subagent_buf, &mut subagent_turn);
                flush_bgtasks(&mut rows, &mut bgtask_buf, &mut bgtask_turn);

                rows.push(GroupedRow::Assistant(msg.clone()));
            }
            TranscriptItem::QuestionAnswer(qa) => {
                flush_work(&mut rows, &mut work_buf, &mut work_turn, &mut work_focus);
                flush_subagents(&mut rows, &mut subagent_buf, &mut subagent_turn);
                flush_bgtasks(&mut rows, &mut bgtask_buf, &mut bgtask_turn);

                rows.push(GroupedRow::QuestionAnswer(qa.clone()));
            }
            TranscriptItem::Notice(notice) => {
                flush_work(&mut rows, &mut work_buf, &mut work_turn, &mut work_focus);
                flush_subagents(&mut rows, &mut subagent_buf, &mut subagent_turn);
                flush_bgtasks(&mut rows, &mut bgtask_buf, &mut bgtask_turn);

                rows.push(GroupedRow::Notice(notice.clone()));
            }
            TranscriptItem::Artifact(artifact) => {
                flush_work(&mut rows, &mut work_buf, &mut work_turn, &mut work_focus);
                flush_subagents(&mut rows, &mut subagent_buf, &mut subagent_turn);
                flush_bgtasks(&mut rows, &mut bgtask_buf, &mut bgtask_turn);

                rows.push(GroupedRow::Artifact(artifact.clone()));
            }
            TranscriptItem::TurnStatus(status) => {
                flush_work(&mut rows, &mut work_buf, &mut work_turn, &mut work_focus);
                flush_subagents(&mut rows, &mut subagent_buf, &mut subagent_turn);
                flush_bgtasks(&mut rows, &mut bgtask_buf, &mut bgtask_turn);

                if active_turn != Some(status.turn) {
                    flush_turn_diffs(&mut rows, status.turn, &mut turn_diffs);
                }

                saw_turn_status = true;

                rows.push(GroupedRow::TurnStatus(status.clone()));
            }
        }
    }

    flush_work(&mut rows, &mut work_buf, &mut work_turn, &mut work_focus);
    flush_subagents(&mut rows, &mut subagent_buf, &mut subagent_turn);
    flush_bgtasks(&mut rows, &mut bgtask_buf, &mut bgtask_turn);

    if let Some(last_turn) = current_turn
        && active_turn != Some(last_turn)
    {
        flush_turn_diffs(&mut rows, last_turn, &mut turn_diffs);
    }

    rows
}

fn flush_work(
    rows: &mut Vec<GroupedRow>,
    buf: &mut Vec<WorkStep>,
    turn_slot: &mut Option<u32>,
    focus_slot: &mut Option<String>,
) {
    let focus_label = focus_slot.take();

    let Some(turn) = turn_slot.take() else {
        buf.clear();

        return;
    };

    if buf.is_empty() {
        return;
    }

    if buf.len() == 1 {
        let single = buf.remove(0);

        match single {
            WorkStep::Thought(thought) => rows.push(GroupedRow::SingleThought(thought)),
            WorkStep::ToolCall(tool) => rows.push(GroupedRow::SingleToolCall(tool)),
        }

        return;
    }

    let steps = mem::take(buf);

    let first_id = match &steps[0] {
        WorkStep::Thought(t) => t.id.as_str(),
        WorkStep::ToolCall(tc) => tc.id.as_str(),
    };

    let mut is_streaming = false;
    let mut completed_count = 0;
    let mut failed_count = 0;
    let mut active_preview = None;

    for step in &steps {
        match step {
            WorkStep::Thought(t) => {
                if t.streaming {
                    is_streaming = true;
                    active_preview =
                        extract_thought_headline(&t.text).or_else(|| Some("Thinking…".to_string()));
                } else {
                    completed_count += 1;
                }
            }
            WorkStep::ToolCall(tc) => match tc.status {
                ToolCallStatus::Pending | ToolCallStatus::InProgress => {
                    is_streaming = true;
                    active_preview = Some(tool_preview_label(tc));
                }
                ToolCallStatus::Completed => completed_count += 1,
                ToolCallStatus::Failed | ToolCallStatus::Cancelled => failed_count += 1,
            },
        }
    }

    if is_streaming && let Some(explicit_focus) = focus_label {
        active_preview = Some(explicit_focus);
    }

    rows.push(GroupedRow::WorkGroup(WorkGroupRow {
        id: format!("wg-{first_id}"),
        turn,
        steps,
        is_streaming,
        completed_count,
        failed_count,
        active_preview,
    }));
}

fn flush_subagents(
    rows: &mut Vec<GroupedRow>,
    buf: &mut Vec<SubagentItem>,
    turn_slot: &mut Option<u32>,
) {
    let Some(turn) = turn_slot.take() else {
        buf.clear();

        return;
    };

    if buf.is_empty() {
        return;
    }

    let items = mem::take(buf);
    let first_id = items[0].id.as_str();

    rows.push(GroupedRow::SubagentGroup {
        id: format!("subgrp-{first_id}"),
        turn,
        items,
    });
}

fn flush_bgtasks(
    rows: &mut Vec<GroupedRow>,
    buf: &mut Vec<BackgroundTaskItem>,
    turn_slot: &mut Option<u32>,
) {
    let Some(turn) = turn_slot.take() else {
        buf.clear();

        return;
    };

    if buf.is_empty() {
        return;
    }

    let items = mem::take(buf);
    let first_id = items[0].id.as_str();

    rows.push(GroupedRow::BackgroundTaskGroup {
        id: format!("bggrp-{first_id}"),
        turn,
        items,
    });
}

fn flush_turn_diffs(rows: &mut Vec<GroupedRow>, turn: u32, diffs: &mut Vec<(String, ToolDiff)>) {
    if diffs.is_empty() {
        return;
    }

    let mut order: Vec<String> = Vec::new();
    let mut merged: HashMap<String, FileDiffSummary> = HashMap::new();

    for (key, diff) in diffs.drain(..) {
        let (added, deleted) = diff_line_counts(&diff);
        let kind = infer_change_kind(&diff);
        let truncated = diff.truncated == Some(true);

        if let Some(existing) = merged.get_mut(&key) {
            existing.added = existing.added.saturating_add(added);
            existing.deleted = existing.deleted.saturating_add(deleted);
            existing.change_kind = merge_change_kind(existing.change_kind, kind);
            existing.truncated |= truncated;
            existing.diff = diff;
        } else {
            order.push(key.clone());

            merged.insert(
                key,
                FileDiffSummary {
                    path: diff.path.clone(),
                    change_kind: kind,
                    added,
                    deleted,
                    truncated,
                    diff,
                },
            );
        }
    }

    let mut files = Vec::with_capacity(order.len());
    let mut total_added = 0u32;
    let mut total_deleted = 0u32;
    let mut partial = false;

    for key in order {
        if let Some(summary) = merged.remove(&key) {
            total_added = total_added.saturating_add(summary.added);
            total_deleted = total_deleted.saturating_add(summary.deleted);
            partial |= summary.truncated;

            files.push(summary);
        }
    }

    if !files.is_empty() {
        rows.push(GroupedRow::TurnDiffRollup(TurnDiffRollup {
            id: format!("diff-rollup-{turn}"),
            turn,
            files,
            total_added,
            total_deleted,
            partial,
        }));
    }
}

fn is_internal_progress_tool(tool: &ToolCallItem) -> bool {
    tool.name.eq_ignore_ascii_case("update_focus") || tool.name.eq_ignore_ascii_case("update_steps")
}

fn extract_focus_label(tool: &ToolCallItem) -> Option<String> {
    let title = tool.title.trim();

    if !title.is_empty() && !title.eq_ignore_ascii_case("update_focus") {
        return Some(truncate_chars(title, 120));
    }

    if let Some(input) = tool.input_text.as_deref() {
        let trimmed = input.trim();

        if let Ok(serde_json::Value::Object(map)) =
            serde_json::from_str::<serde_json::Value>(trimmed)
            && let Some(focus) = map.get("focus").and_then(serde_json::Value::as_str)
        {
            let focus = focus.trim();

            if !focus.is_empty() {
                return Some(truncate_chars(focus, 120));
            }
        } else if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("update_focus") {
            return Some(truncate_chars(trimmed, 120));
        }
    }

    None
}

fn extract_thought_headline(text: &str) -> Option<String> {
    for raw_line in text.lines() {
        let trimmed = raw_line.trim().trim_matches(['*', '#', '-', '`', ' ']);

        if trimmed.len() >= 4 {
            return Some(truncate_chars(trimmed, 72));
        }
    }

    None
}

fn is_generic_tool_title(title: &str) -> bool {
    let lower = title.trim().to_ascii_lowercase();

    lower.is_empty()
        || matches!(
            lower.as_str(),
            "tool call"
                | "run_command"
                | "run command"
                | "exec_command"
                | "shell_command"
                | "execute"
                | "bash"
                | "shell"
                | "pwsh"
                | "exec"
                | "read_file"
                | "view_file"
                | "open_file"
                | "cat"
                | "read"
                | "edit_file"
                | "write_file"
                | "replace_file_content"
                | "multi_replace_file_content"
                | "apply_patch"
                | "write_to_file"
                | "edit"
                | "write"
                | "grep_search"
                | "find_by_name"
                | "search_web"
                | "grep"
                | "glob"
                | "search"
                | "read_url_content"
                | "web_fetch"
                | "fetch"
                | "update_focus"
                | "update_steps"
        )
}

fn short_display_path(path: &str) -> &str {
    let trimmed = path.trim();

    trimmed
        .rsplit(['/', '\\'])
        .find(|seg| !seg.is_empty())
        .unwrap_or(trimmed)
}

fn summarize_input_text(input: &str) -> Option<String> {
    let trimmed = input.trim();

    if trimmed.is_empty() {
        return None;
    }

    if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(trimmed) {
        for key in [
            "toolSummary",
            "focus",
            "CommandLine",
            "command",
            "cmd",
            "query",
            "Query",
            "pattern",
            "Pattern",
            "url",
            "Url",
            "Path",
            "path",
            "file_path",
            "TargetFile",
        ] {
            if let Some(val) = map.get(key).and_then(serde_json::Value::as_str) {
                let compact = val.split_whitespace().collect::<Vec<_>>().join(" ");

                if !compact.is_empty() {
                    let display = if matches!(key, "Path" | "path" | "file_path" | "TargetFile") {
                        short_display_path(&compact).to_string()
                    } else {
                        compact
                    };

                    return Some(truncate_chars(&display, 96));
                }
            }
        }
    }

    let first_line = trimmed
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let compact = first_line.split_whitespace().collect::<Vec<_>>().join(" ");

    if compact.is_empty() {
        None
    } else {
        Some(truncate_chars(&compact, 96))
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        format!(
            "{}…",
            text.chars()
                .take(max_chars.saturating_sub(1))
                .collect::<String>()
        )
    }
}

fn tool_preview_label(tc: &ToolCallItem) -> String {
    let title = tc.title.trim();

    if !is_generic_tool_title(title) {
        return truncate_chars(title, 100);
    }

    if let Some(diff) = tc.diffs.as_ref().and_then(|d| d.first()) {
        return short_display_path(&diff.path).to_string();
    }

    if let Some(loc) = tc.locations.first() {
        return short_display_path(&loc.path).to_string();
    }

    if let Some(summary) = tc.input_text.as_deref().and_then(summarize_input_text) {
        return summary;
    }

    match tc.tool_kind {
        ToolCallKind::Read => "Reading file…".to_string(),
        ToolCallKind::Edit => "Editing file…".to_string(),
        ToolCallKind::Execute => "Running command…".to_string(),
        ToolCallKind::Search => "Searching…".to_string(),
        ToolCallKind::Fetch => "Fetching…".to_string(),
        _ => tc.name.replace('_', " "),
    }
}

fn normalize_diff_key(path: &str) -> String {
    path.replace('\\', "/").trim().to_string()
}

fn infer_change_kind(diff: &ToolDiff) -> ToolDiffChangeKind {
    if let Some(kind) = diff.change_kind {
        return kind;
    }

    match diff.old_text.as_deref() {
        None => ToolDiffChangeKind::Added,
        Some("") if !diff.new_text.is_empty() => ToolDiffChangeKind::Added,
        Some(old) if !old.is_empty() && diff.new_text.is_empty() => ToolDiffChangeKind::Deleted,
        _ => ToolDiffChangeKind::Edited,
    }
}

fn merge_change_kind(first: ToolDiffChangeKind, next: ToolDiffChangeKind) -> ToolDiffChangeKind {
    match (first, next) {
        (_, ToolDiffChangeKind::Deleted) => ToolDiffChangeKind::Deleted,
        (ToolDiffChangeKind::Added, ToolDiffChangeKind::Edited) => ToolDiffChangeKind::Added,
        (ToolDiffChangeKind::Deleted, ToolDiffChangeKind::Added) => ToolDiffChangeKind::Edited,
        _ => next,
    }
}

fn diff_line_counts(diff: &ToolDiff) -> (u32, u32) {
    if let Some(pre) = &diff.precomputed {
        return (pre.added, pre.deleted);
    }

    let lines = compute_diff_lines(diff);

    let mut added = 0u32;
    let mut deleted = 0u32;

    for line in &lines {
        match line.kind {
            DiffLineKind::Added => added = added.saturating_add(1),
            DiffLineKind::Deleted => deleted = deleted.saturating_add(1),
            DiffLineKind::Context | DiffLineKind::Gap => {}
        }
    }

    (added, deleted)
}

struct StrSliceSource<'a>(&'a [&'a str]);

impl<'a> TokenSource for StrSliceSource<'a> {
    type Token = &'a str;

    type Tokenizer = Copied<slice::Iter<'a, &'a str>>;

    fn tokenize(&self) -> Self::Tokenizer {
        self.0.iter().copied()
    }

    fn estimate_tokens(&self) -> u32 {
        self.0.len().min(u32::MAX as usize) as u32
    }
}

/// Converts a `ToolDiff` into render-ready unified lines, preferring host precomputed hunks.
pub fn compute_diff_lines(diff: &ToolDiff) -> Vec<DiffLine> {
    if let Some(pre) = &diff.precomputed
        && !pre.hunks.is_empty()
    {
        return lines_from_precomputed(pre);
    }

    let old_lines: Vec<&str> = diff
        .old_text
        .as_deref()
        .map(split_lines)
        .unwrap_or_default();

    let new_lines: Vec<&str> = split_lines(&diff.new_text);

    if old_lines.is_empty() && new_lines.is_empty() {
        return Vec::new();
    }

    let input = InternedInput::new(StrSliceSource(&old_lines), StrSliceSource(&new_lines));

    let mut computed = Diff::compute(Algorithm::Histogram, &input);

    computed.postprocess_lines(&input);

    let mut hunks: Vec<(usize, usize, usize, usize)> = Vec::new();

    for hunk in computed.hunks() {
        let before_start = (hunk.before.start as usize).saturating_sub(DIFF_CONTEXT_LINES);
        let before_end = (hunk.before.end as usize + DIFF_CONTEXT_LINES).min(old_lines.len());
        let after_start = (hunk.after.start as usize).saturating_sub(DIFF_CONTEXT_LINES);
        let after_end = (hunk.after.end as usize + DIFF_CONTEXT_LINES).min(new_lines.len());

        if let Some(prev) = hunks.last_mut()
            && before_start <= prev.1
        {
            prev.1 = prev.1.max(before_end);
            prev.3 = prev.3.max(after_end);
        } else {
            hunks.push((before_start, before_end, after_start, after_end));
        }
    }

    let mut out = Vec::new();

    for (hunk_idx, (b_start, b_end, a_start, a_end)) in hunks.into_iter().enumerate() {
        if out.len() >= MAX_DISPLAY_DIFF_LINES {
            break;
        }

        if hunk_idx > 0 {
            out.push(DiffLine {
                kind: DiffLineKind::Gap,
                old_line: None,
                new_line: None,
                text: format!(
                    "@@ -{},{} +{},{} @@",
                    b_start + 1,
                    b_end.saturating_sub(b_start),
                    a_start + 1,
                    a_end.saturating_sub(a_start)
                ),
            });
        }

        let mut old_cursor = b_start;
        let mut new_cursor = a_start;

        for change in computed.hunks() {
            let cb_start = change.before.start as usize;
            let cb_end = change.before.end as usize;
            let ca_start = change.after.start as usize;
            let ca_end = change.after.end as usize;

            if cb_end <= b_start && ca_end <= a_start {
                continue;
            }

            if cb_start >= b_end && ca_start >= a_end {
                break;
            }

            while old_cursor < cb_start
                && new_cursor < ca_start
                && out.len() < MAX_DISPLAY_DIFF_LINES
            {
                out.push(DiffLine {
                    kind: DiffLineKind::Context,
                    old_line: Some((old_cursor + 1) as u32),
                    new_line: Some((new_cursor + 1) as u32),
                    text: old_lines[old_cursor].to_string(),
                });

                old_cursor += 1;
                new_cursor += 1;
            }

            while old_cursor < cb_end && out.len() < MAX_DISPLAY_DIFF_LINES {
                out.push(DiffLine {
                    kind: DiffLineKind::Deleted,
                    old_line: Some((old_cursor + 1) as u32),
                    new_line: None,
                    text: old_lines[old_cursor].to_string(),
                });

                old_cursor += 1;
            }

            while new_cursor < ca_end && out.len() < MAX_DISPLAY_DIFF_LINES {
                out.push(DiffLine {
                    kind: DiffLineKind::Added,
                    old_line: None,
                    new_line: Some((new_cursor + 1) as u32),
                    text: new_lines[new_cursor].to_string(),
                });

                new_cursor += 1;
            }
        }

        while old_cursor < b_end && new_cursor < a_end && out.len() < MAX_DISPLAY_DIFF_LINES {
            out.push(DiffLine {
                kind: DiffLineKind::Context,
                old_line: Some((old_cursor + 1) as u32),
                new_line: Some((new_cursor + 1) as u32),
                text: old_lines[old_cursor].to_string(),
            });

            old_cursor += 1;
            new_cursor += 1;
        }
    }

    out
}

fn lines_from_precomputed(pre: &PrecomputedToolDiff) -> Vec<DiffLine> {
    let mut out = Vec::new();

    for (hunk_idx, hunk) in pre.hunks.iter().enumerate() {
        if out.len() >= MAX_DISPLAY_DIFF_LINES {
            break;
        }

        if hunk_idx > 0 {
            out.push(DiffLine {
                kind: DiffLineKind::Gap,
                old_line: None,
                new_line: None,
                text: format!(
                    "@@ -{},{} +{},{} @@",
                    hunk.old_start, hunk.old_count, hunk.new_start, hunk.new_count
                ),
            });
        }

        let mut old_no = hunk.old_start;
        let mut new_no = hunk.new_start;

        for raw in &hunk.lines {
            if out.len() >= MAX_DISPLAY_DIFF_LINES {
                break;
            }

            let mut chars = raw.chars();

            let prefix = chars.next().unwrap_or(' ');
            let body = chars.as_str().to_string();

            match prefix {
                '+' => {
                    out.push(DiffLine {
                        kind: DiffLineKind::Added,
                        old_line: None,
                        new_line: Some(new_no),
                        text: body,
                    });

                    new_no = new_no.saturating_add(1);
                }
                '-' => {
                    out.push(DiffLine {
                        kind: DiffLineKind::Deleted,
                        old_line: Some(old_no),
                        new_line: None,
                        text: body,
                    });

                    old_no = old_no.saturating_add(1);
                }
                _ => {
                    out.push(DiffLine {
                        kind: DiffLineKind::Context,
                        old_line: Some(old_no),
                        new_line: Some(new_no),
                        text: body,
                    });

                    old_no = old_no.saturating_add(1);
                    new_no = new_no.saturating_add(1);
                }
            }
        }
    }

    out
}

/// Formats a `ToolDiff` into standard unified diff text suitable for clipboard export.
pub fn format_unified_patch(diff: &ToolDiff) -> String {
    let mut out = String::new();

    let _ = writeln!(&mut out, "--- a/{}", diff.path);
    let _ = writeln!(&mut out, "+++ b/{}", diff.path);

    for line in compute_diff_lines(diff) {
        match line.kind {
            DiffLineKind::Gap => {
                let _ = writeln!(&mut out, "{}", line.text);
            }
            DiffLineKind::Context => {
                let _ = writeln!(&mut out, " {}", line.text);
            }
            DiffLineKind::Added => {
                let _ = writeln!(&mut out, "+{}", line.text);
            }
            DiffLineKind::Deleted => {
                let _ = writeln!(&mut out, "-{}", line.text);
            }
        }
    }

    out
}

fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }

    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect()
}

#[cfg(test)]
mod tests {
    use nmd_protocol::id::{ToolCallId, TranscriptItemId};

    use super::*;

    #[test]
    fn groups_consecutive_work_items_and_rolls_up_turn_diffs() {
        let items = vec![
            TranscriptItem::Thought(Box::new(ThoughtItem {
                id: TranscriptItemId::from("t-1"),
                turn: 1,
                text: "planning".to_string(),
                streaming: false,
                created_at_ms: 10,
            })),
            TranscriptItem::ToolCall(Box::new(ToolCallItem {
                id: TranscriptItemId::from("tc-1"),
                turn: 1,
                tool_call_id: ToolCallId::from("call-1"),
                name: "edit_file".to_string(),
                title: "Edit lib.rs".to_string(),
                tool_kind: ToolCallKind::Edit,
                status: ToolCallStatus::Completed,
                locations: Vec::new(),
                diffs: Some(vec![ToolDiff {
                    path: "src/lib.rs".to_string(),
                    old_text: Some("fn a() {}\n".to_string()),
                    new_text: "fn a() {}\nfn b() {}\n".to_string(),
                    change_kind: Some(ToolDiffChangeKind::Edited),
                    truncated: None,
                    precomputed: None,
                }]),
                images: None,
                html_render: None,
                input_text: None,
                output_text: None,
                exit_code: None,
                created_at_ms: 20,
            })),
        ];

        let rows = group_transcript(&items, None);

        assert_eq!(rows.len(), 2);
        assert!(matches!(rows[0], GroupedRow::WorkGroup(_)));

        let GroupedRow::TurnDiffRollup(rollup) = &rows[1] else {
            panic!("expected turn diff rollup");
        };

        assert_eq!(rollup.files.len(), 1);
        assert_eq!(rollup.total_added, 1);
        assert_eq!(rollup.total_deleted, 0);

        let patch = format_unified_patch(&rollup.files[0].diff);

        assert!(patch.contains("--- a/src/lib.rs"));
        assert!(patch.contains("+fn b() {}"));
    }

    #[test]
    fn filters_internal_progress_tools_and_uses_update_focus_as_active_preview() {
        let items = vec![
            TranscriptItem::ToolCall(Box::new(ToolCallItem {
                id: TranscriptItemId::from("tc-focus"),
                turn: 1,
                tool_call_id: ToolCallId::from("call-focus"),
                name: "update_focus".to_string(),
                title: "Inspecting theme palette".to_string(),
                tool_kind: ToolCallKind::Other,
                status: ToolCallStatus::Completed,
                locations: Vec::new(),
                diffs: None,
                images: None,
                html_render: None,
                input_text: None,
                output_text: None,
                exit_code: None,
                created_at_ms: 10,
            })),
            TranscriptItem::ToolCall(Box::new(ToolCallItem {
                id: TranscriptItemId::from("tc-steps"),
                turn: 1,
                tool_call_id: ToolCallId::from("call-steps"),
                name: "update_steps".to_string(),
                title: "update_steps".to_string(),
                tool_kind: ToolCallKind::Other,
                status: ToolCallStatus::Completed,
                locations: Vec::new(),
                diffs: None,
                images: None,
                html_render: None,
                input_text: None,
                output_text: None,
                exit_code: None,
                created_at_ms: 15,
            })),
            TranscriptItem::Thought(Box::new(ThoughtItem {
                id: TranscriptItemId::from("t-1"),
                turn: 1,
                text: "Checking colors".to_string(),
                streaming: false,
                created_at_ms: 20,
            })),
            TranscriptItem::ToolCall(Box::new(ToolCallItem {
                id: TranscriptItemId::from("tc-cmd"),
                turn: 1,
                tool_call_id: ToolCallId::from("call-cmd"),
                name: "run_command".to_string(),
                title: "run_command".to_string(),
                tool_kind: ToolCallKind::Execute,
                status: ToolCallStatus::InProgress,
                locations: Vec::new(),
                diffs: None,
                images: None,
                html_render: None,
                input_text: Some("cargo test -p nmd_remote_core".to_string()),
                output_text: None,
                exit_code: None,
                created_at_ms: 25,
            })),
        ];

        let rows = group_transcript(&items, Some(1));

        assert_eq!(rows.len(), 1);
        let GroupedRow::WorkGroup(wg) = &rows[0] else {
            panic!("expected work group");
        };

        assert_eq!(wg.steps.len(), 2);
        assert!(wg.is_streaming);
        assert_eq!(
            wg.active_preview.as_deref(),
            Some("Inspecting theme palette")
        );
    }
}
