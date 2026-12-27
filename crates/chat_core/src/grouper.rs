//! Semantic transcript grouping helpers shared by desktop, mobile, and web clients:
//! per-turn diff deduplication, tool presentation extraction, and work-group summaries.

use std::borrow::Borrow;
use std::collections::HashMap;

use nmd_base::format::{collapse_whitespace, truncate_chars_bounded, truncate_chars_plain};
use nmd_base::path::{
    normalize_local_path, normalize_path_for_compare_with, short_display_path,
    starts_with_ignore_ascii_case, strip_ascii_prefix,
};
use nmd_protocol::chat::{ToolCallItem, ToolCallType, ToolDiff, ToolDiffChangeType};
use serde_json::Value;

use crate::diff::{infer_tool_diff_change_kind, tool_diff_line_counts};
use crate::legacy_compat::is_legacy_internal_progress_tool_name;

const MAX_COMPACT_TOOL_LABEL_CHARS: usize = 120;
const MAX_MEANINGFUL_TITLE_CHARS: usize = 110;
const MAX_TOOL_INPUT_SUMMARY_CHARS: usize = 100;
const MAX_TOOL_PREVIEW_LABEL_CHARS: usize = 100;

const SUMMARY_INPUT_KEYS: &[&str] = &["toolSummary", "focus"];
const COMMAND_INPUT_KEYS: &[&str] = &["CommandLine", "command", "cmd"];
const SEARCH_INPUT_KEYS: &[&str] = &["query", "Query", "pattern", "Pattern"];
const URL_INPUT_KEYS: &[&str] = &["url", "Url", "uri", "URI"];

const PATH_INPUT_KEYS: &[&str] = &[
    "Path",
    "path",
    "AbsolutePath",
    "file_path",
    "filePath",
    "filepath",
    "TargetFile",
    "target_file",
    "DirectoryPath",
    "SearchPath",
    "filename",
];

const DESCRIPTION_INPUT_KEYS: &[&str] = &["description"];

const READ_TITLE_PREFIXES: &[&str] = &[
    "Read ",
    "Reading ",
    "View ",
    "Viewing ",
    "Open ",
    "Opening ",
    "Analyze ",
    "Analyzed ",
    "Analyzing ",
];

const EDIT_TITLE_PREFIXES: &[&str] = &[
    "Edit ", "Edited ", "Editing ", "Write ", "Writing ", "Update ", "Modify ",
];

const DELETE_TITLE_PREFIXES: &[&str] = &["Delete ", "Deleted ", "Deleting ", "Remove ", "Removed "];
const MOVE_TITLE_PREFIXES: &[&str] = &["Move ", "Moved ", "Moving ", "Rename ", "Renamed "];

/// Normalizes a diff file path into a stable deduplication key across slash styles and whitespace.
pub fn normalize_diff_path_key(path: &str) -> String {
    let local = normalize_local_path(path);
    normalize_path_for_compare_with(&local, false)
}

/// Summary of the latest diff for a single file within a turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnDiffFileEntry {
    pub path: String,
    pub change_type: ToolDiffChangeType,
    pub added: u32,
    pub deleted: u32,
    pub truncated: bool,
    pub diff: ToolDiff,
}

/// Aggregated per-turn diff rollup computed from the latest diff snapshot of each touched file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurnDiffRollupSummary {
    pub files: Vec<TurnDiffFileEntry>,
    pub total_added: u32,
    pub total_deleted: u32,
    pub partial: bool,
}

/// Computes per-file diff statistics from a single `ToolDiff` snapshot using `tool_diff_line_counts`.
pub fn build_turn_diff_file_entry(diff: ToolDiff) -> TurnDiffFileEntry {
    let (added, deleted) = tool_diff_line_counts(&diff);
    let change_type = infer_tool_diff_change_kind(&diff);
    let truncated = diff.truncated == Some(true);

    TurnDiffFileEntry {
        path: diff.path.clone(),
        change_type,
        added,
        deleted,
        truncated,
        diff,
    }
}

/// Deduplicates per-turn file diffs by normalized path while preserving first-seen order
/// and retaining only the latest diff snapshot for each file.
#[derive(Clone, Debug)]
pub struct TurnDiffAccumulator<D = ToolDiff, M = ()> {
    entries: Vec<(D, M)>,
    indices: HashMap<String, usize>,
}

impl<D, M> Default for TurnDiffAccumulator<D, M> {
    fn default() -> Self {
        Self::new()
    }
}

impl<D, M> TurnDiffAccumulator<D, M> {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            indices: HashMap::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.indices.clear();
    }

    pub fn entries(&self) -> &[(D, M)] {
        &self.entries
    }

    /// Records a file diff with caller-defined metadata, replacing any earlier entry for the
    /// same normalized path so counts always match the latest displayed diff.
    pub fn record_with_meta(&mut self, diff: D, meta: M)
    where
        D: Borrow<ToolDiff>,
    {
        let key = normalize_diff_path_key(&diff.borrow().path);

        if let Some(&pos) = self.indices.get(&key) {
            self.entries[pos] = (diff, meta);
        } else {
            let pos = self.entries.len();
            self.indices.insert(key, pos);
            self.entries.push((diff, meta));
        }
    }
}

impl<D: Borrow<ToolDiff>> TurnDiffAccumulator<D, ()> {
    /// Records a file diff, replacing any earlier entry for the same normalized path.
    pub fn record(&mut self, diff: D) {
        self.record_with_meta(diff, ());
    }
}

impl TurnDiffAccumulator<ToolDiff, ()> {
    /// Records a slice of tool diffs by cloning each diff into the accumulator.
    pub fn extend_diffs(&mut self, diffs: &[ToolDiff]) {
        for diff in diffs {
            self.record(diff.clone());
        }
    }

    /// Drains all latest per-file diffs and computes each entry's line counts from that latest diff.
    pub fn drain_file_entries(&mut self) -> Vec<TurnDiffFileEntry> {
        self.indices.clear();
        self.entries
            .drain(..)
            .map(|(diff, ())| build_turn_diff_file_entry(diff))
            .collect()
    }

    /// Consumes the accumulator into per-file diff entries.
    pub fn into_file_entries(mut self) -> Vec<TurnDiffFileEntry> {
        self.drain_file_entries()
    }

    /// Drains all latest per-file diffs and computes the turn rollup totals.
    pub fn drain_rollup(&mut self) -> TurnDiffRollupSummary {
        let files = self.drain_file_entries();
        let mut total_added = 0u32;
        let mut total_deleted = 0u32;
        let mut partial = false;

        for file in &files {
            total_added = total_added.saturating_add(file.added);
            total_deleted = total_deleted.saturating_add(file.deleted);
            partial |= file.truncated;
        }

        TurnDiffRollupSummary {
            files,
            total_added,
            total_deleted,
            partial,
        }
    }

    /// Consumes the accumulator into a turn diff rollup summary.
    pub fn into_rollup(mut self) -> TurnDiffRollupSummary {
        self.drain_rollup()
    }
}

fn infer_tool_type_from_identifier(raw: &str) -> Option<ToolCallType> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "run_command" | "run command" | "bash" | "shell" | "shell_command" | "exec_command"
        | "pwsh" | "execute" | "exec" => Some(ToolCallType::Execute),
        "read_file" | "view_file" | "open_file" | "cat" | "read" => Some(ToolCallType::Read),
        "edit_file"
        | "write_file"
        | "replace_file_content"
        | "multi_replace_file_content"
        | "apply_patch"
        | "write_to_file"
        | "edit"
        | "write" => Some(ToolCallType::Edit),
        "delete_file" | "remove_file" | "delete" => Some(ToolCallType::Delete),
        "move_file" | "rename_file" | "move" => Some(ToolCallType::Move),
        "grep_search" | "find_by_name" | "search_web" | "grep" | "glob" | "ripgrep" | "find"
        | "search" => Some(ToolCallType::Search),
        "read_url_content" | "fetch" | "web_fetch" | "http_get" => Some(ToolCallType::Fetch),
        "think" | "thought" => Some(ToolCallType::Think),
        "switch_mode" => Some(ToolCallType::SwitchMode),
        _ => None,
    }
}

fn has_any_ascii_prefix(input: &str, prefixes: &[&str]) -> bool {
    prefixes
        .iter()
        .any(|prefix| starts_with_ignore_ascii_case(input, prefix))
}

fn infer_tool_type_from_title(title: &str) -> Option<ToolCallType> {
    let trimmed = title.trim();

    if trimmed.is_empty() {
        return None;
    }

    if let Some(exact) = infer_tool_type_from_identifier(trimmed) {
        return Some(exact);
    }

    if has_any_ascii_prefix(trimmed, READ_TITLE_PREFIXES) {
        return Some(ToolCallType::Read);
    }
    if has_any_ascii_prefix(trimmed, EDIT_TITLE_PREFIXES) {
        return Some(ToolCallType::Edit);
    }
    if has_any_ascii_prefix(trimmed, DELETE_TITLE_PREFIXES) {
        return Some(ToolCallType::Delete);
    }
    if has_any_ascii_prefix(trimmed, MOVE_TITLE_PREFIXES) {
        return Some(ToolCallType::Move);
    }
    if has_any_ascii_prefix(
        trimmed,
        &[
            "Run ",
            "Ran ",
            "Running ",
            "Exec ",
            "Execute ",
            "Executing ",
        ],
    ) {
        return Some(ToolCallType::Execute);
    }
    if has_any_ascii_prefix(
        trimmed,
        &[
            "Search ",
            "Searched ",
            "Searching ",
            "Grep ",
            "Find ",
            "Finding ",
        ],
    ) {
        return Some(ToolCallType::Search);
    }
    if has_any_ascii_prefix(trimmed, &["Fetch ", "Fetched ", "Fetching "]) {
        return Some(ToolCallType::Fetch);
    }
    if has_any_ascii_prefix(trimmed, &["Think ", "Thought ", "Thinking "]) {
        return Some(ToolCallType::Think);
    }

    None
}

/// Resolves the concrete [`ToolCallType`] for a tool call, inferring a specific kind from its
/// tool name or title prefix when `raw_type` is [`ToolCallType::Other`].
pub fn effective_tool_type(
    raw_type: ToolCallType,
    title: &str,
    name: Option<&str>,
) -> ToolCallType {
    if raw_type != ToolCallType::Other {
        return raw_type;
    }

    if let Some(tool_name) = name
        && let Some(inferred) = infer_tool_type_from_identifier(tool_name)
    {
        return inferred;
    }

    infer_tool_type_from_title(title).unwrap_or(ToolCallType::Other)
}

/// Returns the past-tense display verb for a [`ToolCallType`].
pub const fn tool_verb_label(ty: ToolCallType) -> &'static str {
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

/// Returns whether `title` is empty or a generic tool name that should defer to a path,
/// command, or input summary when building user-facing labels.
pub fn is_generic_tool_title(title: &str) -> bool {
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
                | "delete_file"
                | "remove_file"
                | "delete"
                | "move_file"
                | "rename_file"
                | "move"
                | "grep_search"
                | "find_by_name"
                | "search_web"
                | "grep"
                | "glob"
                | "search"
                | "read_url_content"
                | "web_fetch"
                | "fetch"
        )
        || is_legacy_internal_progress_tool_name(&lower)
}

/// Strips a leading action prefix from a tool title and shortens path-like single tokens.
pub fn clean_path_target(text: &str, strip_prefixes: &[&str]) -> String {
    let mut cleaned = text.trim();

    for prefix in strip_prefixes {
        if let Some(remainder) = strip_ascii_prefix(cleaned, prefix) {
            let trimmed_rest = remainder.trim();
            if !trimmed_rest.is_empty() {
                cleaned = trimmed_rest;
                break;
            }
        }
    }

    if !cleaned.contains(' ') && (cleaned.contains('/') || cleaned.contains('\\')) {
        return short_display_path(cleaned);
    }

    cleaned.to_string()
}

fn is_path_input_key(key: &str) -> bool {
    PATH_INPUT_KEYS.contains(&key)
}

fn prioritized_input_key_groups(kind: ToolCallType) -> [&'static [&'static str]; 6] {
    match kind {
        ToolCallType::Execute => [
            SUMMARY_INPUT_KEYS,
            COMMAND_INPUT_KEYS,
            DESCRIPTION_INPUT_KEYS,
            SEARCH_INPUT_KEYS,
            URL_INPUT_KEYS,
            PATH_INPUT_KEYS,
        ],
        ToolCallType::Read | ToolCallType::Edit | ToolCallType::Delete | ToolCallType::Move => [
            PATH_INPUT_KEYS,
            SUMMARY_INPUT_KEYS,
            URL_INPUT_KEYS,
            COMMAND_INPUT_KEYS,
            SEARCH_INPUT_KEYS,
            DESCRIPTION_INPUT_KEYS,
        ],
        ToolCallType::Search => [
            SEARCH_INPUT_KEYS,
            SUMMARY_INPUT_KEYS,
            PATH_INPUT_KEYS,
            URL_INPUT_KEYS,
            COMMAND_INPUT_KEYS,
            DESCRIPTION_INPUT_KEYS,
        ],
        ToolCallType::Fetch => [
            URL_INPUT_KEYS,
            SUMMARY_INPUT_KEYS,
            SEARCH_INPUT_KEYS,
            PATH_INPUT_KEYS,
            COMMAND_INPUT_KEYS,
            DESCRIPTION_INPUT_KEYS,
        ],
        ToolCallType::Think | ToolCallType::SwitchMode | ToolCallType::Other => [
            SUMMARY_INPUT_KEYS,
            COMMAND_INPUT_KEYS,
            SEARCH_INPUT_KEYS,
            URL_INPUT_KEYS,
            PATH_INPUT_KEYS,
            DESCRIPTION_INPUT_KEYS,
        ],
    }
}

fn format_first_line_summary(text: &str) -> Option<String> {
    let first_line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let compact = collapse_whitespace(first_line);

    (!compact.is_empty()).then(|| truncate_chars_bounded(&compact, MAX_TOOL_INPUT_SUMMARY_CHARS))
}

/// Extracts a concise single-line summary from a parsed tool input JSON value, prioritizing keys
/// appropriate for `kind` and formatting path targets with [`short_display_path`].
pub fn extract_tool_input_summary(raw_input: Option<&Value>, kind: ToolCallType) -> Option<String> {
    let value = raw_input?;

    match value {
        Value::Object(map) => {
            for group in prioritized_input_key_groups(kind) {
                for &key in group {
                    if let Some(raw_str) = map.get(key).and_then(Value::as_str) {
                        let compact = collapse_whitespace(raw_str);

                        if compact.is_empty() {
                            continue;
                        }

                        let display = if is_path_input_key(key)
                            || (matches!(key, "uri" | "URI")
                                && (!compact.contains("://")
                                    || starts_with_ignore_ascii_case(&compact, "file://")))
                        {
                            short_display_path(&compact)
                        } else {
                            compact
                        };

                        return Some(truncate_chars_bounded(
                            &display,
                            MAX_TOOL_INPUT_SUMMARY_CHARS,
                        ));
                    }
                }
            }

            None
        }
        Value::String(text) => format_first_line_summary(text),
        _ => None,
    }
}

/// Summarizes raw tool `input_text` (JSON object or plain text) into a concise display snippet.
pub fn summarize_tool_input_text(input: &str, kind: ToolCallType) -> Option<String> {
    let trimmed = input.trim();

    if trimmed.is_empty() {
        return None;
    }

    if trimmed.starts_with('{')
        && let Ok(value) = serde_json::from_str::<Value>(trimmed)
        && let Some(summary) = extract_tool_input_summary(Some(&value), kind)
    {
        return Some(summary);
    }

    format_first_line_summary(trimmed)
}

/// Returns a bounded single-line label for a tool call, preferring a meaningful `title`, then
/// first location, then normalized `input_summary`, then raw `title` or `name`.
pub fn compact_tool_label(tool: &ToolCallItem) -> String {
    if let Some(title) = meaningful_tool_title(&tool.title, MAX_COMPACT_TOOL_LABEL_CHARS) {
        return title;
    }
    if let Some(loc) = tool.locations.first() {
        return short_display_path(&loc.path);
    }
    if let Some(summary) = tool
        .input_summary
        .as_deref()
        .map(collapse_whitespace)
        .filter(|text| !text.is_empty())
    {
        return truncate_chars_plain(&summary, MAX_COMPACT_TOOL_LABEL_CHARS);
    }

    let title = collapse_whitespace(&tool.title);

    if !title.is_empty() {
        return truncate_chars_plain(&title, MAX_COMPACT_TOOL_LABEL_CHARS);
    }

    collapse_whitespace(&tool.name)
}

fn meaningful_tool_title(title: &str, max_chars: usize) -> Option<String> {
    let compact = collapse_whitespace(title);

    if is_generic_tool_title(&compact) {
        None
    } else {
        Some(truncate_chars_bounded(&compact, max_chars))
    }
}

/// Returns the compact preview label used for active tool indicators across clients.
pub fn tool_preview_label(item: &ToolCallItem) -> String {
    let effective = effective_tool_type(item.tool_type, &item.title, Some(&item.name));

    if let Some(title) = meaningful_tool_title(&item.title, MAX_TOOL_PREVIEW_LABEL_CHARS) {
        return title;
    }
    if let Some(diff) = item.diffs.as_ref().and_then(|diffs| diffs.first()) {
        return short_display_path(&diff.path);
    }
    if let Some(loc) = item.locations.first() {
        return short_display_path(&loc.path);
    }
    if let Some(summary) = item
        .input_summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return truncate_chars_bounded(summary, MAX_TOOL_PREVIEW_LABEL_CHARS);
    }
    if let Some(summary) = item
        .input_text
        .as_deref()
        .and_then(|raw| summarize_tool_input_text(raw, effective))
    {
        return summary;
    }

    match effective {
        ToolCallType::Read => "Reading file…".to_string(),
        ToolCallType::Edit => "Editing file…".to_string(),
        ToolCallType::Delete => "Deleting file…".to_string(),
        ToolCallType::Move => "Moving file…".to_string(),
        ToolCallType::Execute => "Running command…".to_string(),
        ToolCallType::Search => "Searching…".to_string(),
        ToolCallType::Fetch => "Fetching…".to_string(),
        ToolCallType::Think => "Thinking…".to_string(),
        ToolCallType::SwitchMode => "Switching mode…".to_string(),
        ToolCallType::Other => {
            let cleaned = item.name.trim().replace('_', " ");

            if cleaned.is_empty() {
                "Running tool…".to_string()
            } else {
                cleaned
            }
        }
    }
}

/// Normalized presentation fields for rendering a single tool call across clients.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolDisplayPresentation {
    pub effective_type: ToolCallType,
    pub verb: &'static str,
    pub target: String,
    pub line_hint: Option<String>,
    pub preview_label: String,
}

/// Builds a [`ToolDisplayPresentation`] for `item`, unifying effective kind inference,
/// action verb selection, path shortening, input key extraction, and preview fallback.
pub fn tool_display_presentation(item: &ToolCallItem) -> ToolDisplayPresentation {
    let effective_type = effective_tool_type(item.tool_type, &item.title, Some(&item.name));
    let preview_label = tool_preview_label(item);
    let meaningful_title = meaningful_tool_title(&item.title, MAX_MEANINGFUL_TITLE_CHARS);

    let input_summary = item
        .input_summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars_bounded(s, MAX_TOOL_INPUT_SUMMARY_CHARS))
        .or_else(|| {
            item.input_text
                .as_deref()
                .and_then(|raw| summarize_tool_input_text(raw, effective_type))
        });

    let first_loc = item.locations.first();

    let loc_name = first_loc.map(|loc| {
        let base = short_display_path(&loc.path);

        if item.locations.len() > 1 {
            format!("{base} (+{})", item.locations.len() - 1)
        } else {
            base
        }
    });

    let single_line_hint = if item.locations.len() == 1 {
        first_loc
            .and_then(|loc| loc.line)
            .map(|line| format!("#L{line}"))
    } else {
        None
    };

    if let Some(diffs) = &item.diffs
        && let Some(first_diff) = diffs.first()
    {
        let verb = match infer_tool_diff_change_kind(first_diff) {
            ToolDiffChangeType::Added => "Created",
            ToolDiffChangeType::Deleted => "Deleted",
            ToolDiffChangeType::Edited => "Edited",
        };

        let base = short_display_path(&first_diff.path);

        let target = if diffs.len() > 1 {
            format!("{base} (+{})", diffs.len() - 1)
        } else {
            base
        };

        return ToolDisplayPresentation {
            effective_type,
            verb,
            target,
            line_hint: None,
            preview_label,
        };
    }

    let verb = tool_verb_label(effective_type);

    let (target, line_hint) = match effective_type {
        ToolCallType::Read => {
            let cleaned_title = meaningful_title
                .as_deref()
                .map(|title| clean_path_target(title, READ_TITLE_PREFIXES));
            let target = loc_name
                .or(cleaned_title)
                .or(input_summary)
                .unwrap_or_else(|| "file".to_string());

            (target, single_line_hint)
        }
        ToolCallType::Execute => {
            let target = meaningful_title
                .or(input_summary)
                .unwrap_or_else(|| "command".to_string());
            (target, None)
        }
        ToolCallType::Edit => {
            let cleaned_title = meaningful_title
                .as_deref()
                .map(|title| clean_path_target(title, EDIT_TITLE_PREFIXES));
            let target = loc_name
                .or(cleaned_title)
                .or(input_summary)
                .unwrap_or_else(|| "file".to_string());

            (target, single_line_hint)
        }
        ToolCallType::Delete => {
            let cleaned_title = meaningful_title
                .as_deref()
                .map(|title| clean_path_target(title, DELETE_TITLE_PREFIXES));
            let target = loc_name
                .or(cleaned_title)
                .or(input_summary)
                .unwrap_or_else(|| "file".to_string());

            (target, None)
        }
        ToolCallType::Move => {
            let cleaned_title = meaningful_title
                .as_deref()
                .map(|title| clean_path_target(title, MOVE_TITLE_PREFIXES));
            let target = loc_name
                .or(cleaned_title)
                .or(input_summary)
                .unwrap_or_else(|| "file".to_string());

            (target, None)
        }
        ToolCallType::Search => {
            let target = meaningful_title
                .or(input_summary)
                .or(loc_name)
                .unwrap_or_else(|| "workspace".to_string());
            (target, None)
        }
        ToolCallType::Fetch => {
            let target = meaningful_title
                .or(input_summary)
                .unwrap_or_else(|| "resource".to_string());
            (target, None)
        }
        ToolCallType::Think => {
            let target = meaningful_title
                .or(input_summary)
                .unwrap_or_else(|| "reasoning".to_string());
            (target, None)
        }
        ToolCallType::SwitchMode => {
            let target = meaningful_title
                .or(input_summary)
                .unwrap_or_else(|| "mode".to_string());
            (target, None)
        }
        ToolCallType::Other => {
            let fallback = item.name.trim().replace('_', " ");

            let target = meaningful_title
                .or(input_summary)
                .or(loc_name)
                .unwrap_or_else(|| {
                    if fallback.is_empty() {
                        "tool".to_string()
                    } else {
                        fallback
                    }
                });

            (target, single_line_hint)
        }
    };

    ToolDisplayPresentation {
        effective_type,
        verb,
        target,
        line_hint,
        preview_label,
    }
}

/// Coarse semantic category for a step inside a work group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkGroupStepKind {
    Thought,
    Read,
    Edit,
    Execute,
    Search,
    Fetch,
    Other,
}

impl WorkGroupStepKind {
    pub const fn from_tool_type(ty: ToolCallType) -> Self {
        match ty {
            ToolCallType::Read => Self::Read,
            ToolCallType::Edit | ToolCallType::Delete | ToolCallType::Move => Self::Edit,
            ToolCallType::Execute => Self::Execute,
            ToolCallType::Search => Self::Search,
            ToolCallType::Fetch => Self::Fetch,
            ToolCallType::Think => Self::Thought,
            ToolCallType::SwitchMode | ToolCallType::Other => Self::Other,
        }
    }
}

/// Lightweight metadata describing one work-group step for semantic summarization.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkGroupStepMeta {
    pub kind: WorkGroupStepKind,
    pub count: usize,
    pub target: Option<String>,
    pub is_active: bool,
}

impl WorkGroupStepMeta {
    pub fn new(
        kind: WorkGroupStepKind,
        count: usize,
        target: Option<String>,
        is_active: bool,
    ) -> Self {
        Self {
            kind,
            count: count.max(1),
            target,
            is_active,
        }
    }

    pub fn thought(is_active: bool) -> Self {
        Self::new(WorkGroupStepKind::Thought, 1, None, is_active)
    }

    /// Derives semantic step metadata from a transcript [`ToolCallItem`].
    pub fn from_tool_call(tool: &ToolCallItem) -> Self {
        let is_active = tool.status.is_active();

        if let Some(diffs) = &tool.diffs
            && !diffs.is_empty()
        {
            let target = (diffs.len() == 1).then(|| short_display_path(&diffs[0].path));
            return Self::new(WorkGroupStepKind::Edit, diffs.len(), target, is_active);
        }

        let effective = effective_tool_type(tool.tool_type, &tool.title, Some(&tool.name));
        let kind = WorkGroupStepKind::from_tool_type(effective);

        let (count, target) = match kind {
            WorkGroupStepKind::Read | WorkGroupStepKind::Edit => {
                let count = tool.locations.len().max(1);
                let target = (tool.locations.len() == 1)
                    .then(|| short_display_path(&tool.locations[0].path));
                (count, target)
            }
            WorkGroupStepKind::Thought
            | WorkGroupStepKind::Execute
            | WorkGroupStepKind::Search
            | WorkGroupStepKind::Fetch
            | WorkGroupStepKind::Other => (1, None),
        };

        Self::new(kind, count, target, is_active)
    }
}

fn plural_count(count: usize, prefix: &str, singular: &str, plural: &str) -> String {
    let noun = if count == 1 { singular } else { plural };

    if prefix.is_empty() {
        format!("{count} {noun}")
    } else {
        format!("{prefix} {count} {noun}")
    }
}

/// Produces a concise semantic summary for a sequence of work-group steps.
///
/// Active groups describe the current in-progress action (such as `"Exploring..."` or
/// `"Editing foo.rs..."`); settled groups summarize completed counts by category
/// (such as `"Analyzed 3 files"`, `"Edited foo.rs"`, `"Ran 2 commands"`, or `"3 reasoning notes"`).
pub fn summarize_work_group(steps: &[WorkGroupStepMeta], is_active: bool) -> String {
    if is_active {
        let current = steps
            .iter()
            .rev()
            .find(|step| step.is_active)
            .or_else(|| steps.last());

        return match current {
            Some(step) => match step.kind {
                WorkGroupStepKind::Read => "Exploring...".to_string(),
                WorkGroupStepKind::Edit => match step.target.as_deref() {
                    Some(target) if !target.is_empty() => format!("Editing {target}..."),
                    _ => "Editing...".to_string(),
                },
                WorkGroupStepKind::Execute => "Running command...".to_string(),
                WorkGroupStepKind::Search => "Searching...".to_string(),
                WorkGroupStepKind::Fetch => "Fetching...".to_string(),
                WorkGroupStepKind::Thought => "Thinking...".to_string(),
                WorkGroupStepKind::Other => "Working...".to_string(),
            },
            None => "Working...".to_string(),
        };
    }

    let mut reads = 0usize;
    let mut edits = 0usize;
    let mut single_edit_target: Option<&str> = None;
    let mut commands = 0usize;
    let mut searches = 0usize;
    let mut fetches = 0usize;
    let mut others = 0usize;
    let mut thoughts = 0usize;

    for step in steps {
        let count = step.count.max(1);

        match step.kind {
            WorkGroupStepKind::Read => reads += count,
            WorkGroupStepKind::Edit => {
                if edits == 0 && count == 1 {
                    single_edit_target = step.target.as_deref().filter(|target| !target.is_empty());
                } else {
                    single_edit_target = None;
                }

                edits += count;
            }
            WorkGroupStepKind::Execute => commands += count,
            WorkGroupStepKind::Search => searches += count,
            WorkGroupStepKind::Fetch => fetches += count,
            WorkGroupStepKind::Other => others += count,
            WorkGroupStepKind::Thought => thoughts += count,
        }
    }

    let mut parts: Vec<String> = Vec::new();

    if reads > 0 {
        parts.push(plural_count(reads, "Analyzed", "file", "files"));
    }

    if edits > 0 {
        let verb = if parts.is_empty() { "Edited" } else { "edited" };

        if edits == 1
            && let Some(target) = single_edit_target
        {
            parts.push(format!("{verb} {target}"));
        } else {
            parts.push(plural_count(edits, verb, "file", "files"));
        }
    }

    if commands > 0 {
        let verb = if parts.is_empty() { "Ran" } else { "ran" };
        parts.push(plural_count(commands, verb, "command", "commands"));
    }

    if searches > 0 {
        let verb = if parts.is_empty() {
            "Searched"
        } else {
            "searched"
        };

        parts.push(plural_count(searches, verb, "time", "times"));
    }

    if fetches > 0 {
        let verb = if parts.is_empty() {
            "Fetched"
        } else {
            "fetched"
        };

        parts.push(plural_count(fetches, verb, "resource", "resources"));
    }

    if others > 0 {
        parts.push(plural_count(others, "", "tool step", "tool steps"));
    }

    if parts.is_empty() {
        if thoughts == 1 {
            return "Thought process".to_string();
        }
        if thoughts > 1 {
            return format!("{thoughts} reasoning notes");
        }

        return "Explored workspace".to_string();
    }

    let mut joined = parts.join(", ");

    if let Some(first) = joined.get_mut(0..1) {
        first.make_ascii_uppercase();
    }

    joined
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{ToolCallId, TranscriptItemId};
    use nmd_protocol::chat::{ToolCallStatus, ToolLocation};
    use serde_json::json;

    use super::*;
    use crate::transcript::{extract_focus_label, is_internal_progress_tool};

    fn sample_tool(name: &str, title: &str, tool_type: ToolCallType) -> ToolCallItem {
        ToolCallItem {
            id: TranscriptItemId::from("tc-1"),
            turn: 1,
            tool_call_id: ToolCallId::from("call-1"),
            name: name.to_string(),
            title: title.to_string(),
            tool_type,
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
            created_at_ms: 100,
        }
    }

    #[test]
    fn turn_diff_accumulator_replaces_same_file_with_latest_diff_and_counts() {
        let mut acc = TurnDiffAccumulator::new();

        let first_edit = ToolDiff {
            path: "src\\lib.rs".to_string(),
            old_text: Some("line1\n".to_string()),
            new_text: "line1\nline2\nline3\n".to_string(),
            change_type: Some(ToolDiffChangeType::Edited),
            truncated: None,
            precomputed: None,
        };

        let second_file = ToolDiff {
            path: "src/helper.rs".to_string(),
            old_text: None,
            new_text: "pub fn ok() {}\n".to_string(),
            change_type: Some(ToolDiffChangeType::Added),
            truncated: None,
            precomputed: None,
        };

        let latest_edit = ToolDiff {
            path: "src/lib.rs".to_string(),
            old_text: Some("line1\n".to_string()),
            new_text: "line1\nline2\n".to_string(),
            change_type: Some(ToolDiffChangeType::Edited),
            truncated: None,
            precomputed: None,
        };

        acc.extend_diffs(&[first_edit, second_file, latest_edit.clone()]);
        let rollup = acc.into_rollup();

        assert_eq!(rollup.files.len(), 2);
        assert_eq!(rollup.files[0].path, "src/lib.rs");
        assert_eq!(rollup.files[0].added, 1);
        assert_eq!(rollup.files[0].deleted, 0);
        assert_eq!(rollup.files[0].diff, latest_edit);
        assert_eq!(rollup.files[1].path, "src/helper.rs");
        assert_eq!(rollup.files[1].added, 1);
        assert_eq!(rollup.files[1].deleted, 0);
        assert_eq!(rollup.total_added, 2);
        assert_eq!(rollup.total_deleted, 0);
        assert!(!rollup.partial);
    }

    #[test]
    fn effective_tool_type_infers_concrete_kind_from_name_and_title() {
        assert_eq!(
            effective_tool_type(ToolCallType::Execute, "Read file", Some("read_file")),
            ToolCallType::Execute
        );
        assert_eq!(
            effective_tool_type(ToolCallType::Other, "Tool Call", Some("run_command")),
            ToolCallType::Execute
        );
        assert_eq!(
            effective_tool_type(
                ToolCallType::Other,
                "Tool Call",
                Some("replace_file_content")
            ),
            ToolCallType::Edit
        );
        assert_eq!(
            effective_tool_type(ToolCallType::Other, "Read crates/app/src/main.rs", None),
            ToolCallType::Read
        );
        assert_eq!(
            effective_tool_type(ToolCallType::Other, "Search for handle_event", None),
            ToolCallType::Search
        );
        assert_eq!(
            effective_tool_type(ToolCallType::Other, "Render chart", Some("html_render")),
            ToolCallType::Other
        );
    }

    #[test]
    fn extract_tool_input_summary_covers_full_key_union_and_shortens_paths() {
        let read_input = json!({
            "AbsolutePath": "/Users/dev/project/crates/app/src/main.rs",
            "description": "Inspect entry point"
        });
        assert_eq!(
            extract_tool_input_summary(Some(&read_input), ToolCallType::Read).as_deref(),
            Some("src/main.rs")
        );

        let search_input = json!({
            "SearchPath": "/Users/dev/project/crates/chat_core",
            "Pattern": "TurnDiffAccumulator"
        });
        assert_eq!(
            extract_tool_input_summary(Some(&search_input), ToolCallType::Search).as_deref(),
            Some("TurnDiffAccumulator")
        );

        let exec_input = json!({
            "path": "/Users/dev/project",
            "cmd": "cargo test -p nmd_chat_core"
        });
        assert_eq!(
            extract_tool_input_summary(Some(&exec_input), ToolCallType::Execute).as_deref(),
            Some("cargo test -p nmd_chat_core")
        );

        let uri_input = json!({
            "uri": "file:///Users/dev/project/docs/guide.md"
        });
        assert_eq!(
            extract_tool_input_summary(Some(&uri_input), ToolCallType::Read).as_deref(),
            Some("docs/guide.md")
        );

        let desc_only = json!({
            "description": "Check deployment status"
        });
        assert_eq!(
            extract_tool_input_summary(Some(&desc_only), ToolCallType::Other).as_deref(),
            Some("Check deployment status")
        );

        for (key, value, expected) in [
            ("command", "git status", "git status"),
            ("file_path", "/repo/src/lib.rs", "src/lib.rs"),
            ("filePath", "/repo/src/grouper.rs", "src/grouper.rs"),
            ("target_file", "/repo/src/app.rs", "src/app.rs"),
            ("DirectoryPath", "/repo/crates/app", "crates/app"),
            ("filename", "/repo/README.md", "repo/README.md"),
            ("pattern", "fn main", "fn main"),
            ("query", "rust gpui", "rust gpui"),
            ("Query", "tokio watch", "tokio watch"),
            (
                "url",
                "https://example.com/docs",
                "https://example.com/docs",
            ),
        ] {
            let payload = json!({ key: value });
            assert_eq!(
                extract_tool_input_summary(Some(&payload), ToolCallType::Other).as_deref(),
                Some(expected),
                "key {key} should extract summary"
            );
        }
    }

    #[test]
    fn tool_display_presentation_formats_diffs_reads_and_commands() {
        let mut read_tool = sample_tool("read_file", "Read /repo/src/lib.rs", ToolCallType::Other);
        read_tool.locations.push(ToolLocation {
            path: "/repo/src/lib.rs".to_string(),
            line: Some(42),
        });
        let read_pres = tool_display_presentation(&read_tool);
        assert_eq!(read_pres.effective_type, ToolCallType::Read);
        assert_eq!(read_pres.verb, "Analyzed");
        assert_eq!(read_pres.target, "src/lib.rs");
        assert_eq!(read_pres.line_hint.as_deref(), Some("#L42"));

        let mut cmd_tool = sample_tool("run_command", "run_command", ToolCallType::Other);
        cmd_tool.input_text = Some(r#"{"command":"cargo check"}"#.to_string());
        let cmd_pres = tool_display_presentation(&cmd_tool);
        assert_eq!(cmd_pres.effective_type, ToolCallType::Execute);
        assert_eq!(cmd_pres.verb, "Ran");
        assert_eq!(cmd_pres.target, "cargo check");
        assert_eq!(cmd_pres.preview_label, "cargo check");

        let mut edit_tool = sample_tool("write_file", "write_file", ToolCallType::Edit);

        edit_tool.diffs = Some(vec![ToolDiff {
            path: "crates/chat_core/src/grouper.rs".to_string(),
            old_text: None,
            new_text: "pub fn hi() {}\n".to_string(),
            change_type: Some(ToolDiffChangeType::Added),
            truncated: None,
            precomputed: None,
        }]);

        let edit_pres = tool_display_presentation(&edit_tool);
        assert_eq!(edit_pres.verb, "Created");
        assert_eq!(edit_pres.target, "src/grouper.rs");
        assert_eq!(edit_pres.preview_label, "src/grouper.rs");
    }

    #[test]
    fn summarize_work_group_covers_explore_edit_execute_think_and_active_states() {
        assert_eq!(
            summarize_work_group(
                &[
                    WorkGroupStepMeta::new(WorkGroupStepKind::Read, 2, None, false),
                    WorkGroupStepMeta::new(WorkGroupStepKind::Read, 1, None, false),
                ],
                false
            ),
            "Analyzed 3 files"
        );
        assert_eq!(
            summarize_work_group(
                &[WorkGroupStepMeta::new(
                    WorkGroupStepKind::Edit,
                    1,
                    Some("foo.rs".to_string()),
                    false,
                )],
                false
            ),
            "Edited foo.rs"
        );
        assert_eq!(
            summarize_work_group(
                &[
                    WorkGroupStepMeta::new(WorkGroupStepKind::Execute, 1, None, false),
                    WorkGroupStepMeta::new(WorkGroupStepKind::Execute, 1, None, false),
                ],
                false
            ),
            "Ran 2 commands"
        );
        assert_eq!(
            summarize_work_group(
                &[
                    WorkGroupStepMeta::thought(false),
                    WorkGroupStepMeta::thought(false),
                    WorkGroupStepMeta::thought(false),
                ],
                false
            ),
            "3 reasoning notes"
        );
        assert_eq!(
            summarize_work_group(&[WorkGroupStepMeta::thought(false)], false),
            "Thought process"
        );
        assert_eq!(
            summarize_work_group(
                &[
                    WorkGroupStepMeta::new(WorkGroupStepKind::Read, 2, None, false),
                    WorkGroupStepMeta::new(WorkGroupStepKind::Execute, 1, None, false),
                ],
                false
            ),
            "Analyzed 2 files, ran 1 command"
        );
        assert_eq!(
            summarize_work_group(
                &[WorkGroupStepMeta::new(
                    WorkGroupStepKind::Read,
                    1,
                    None,
                    true
                )],
                true
            ),
            "Exploring..."
        );
        assert_eq!(
            summarize_work_group(
                &[WorkGroupStepMeta::new(
                    WorkGroupStepKind::Edit,
                    1,
                    Some("foo.rs".to_string()),
                    true,
                )],
                true
            ),
            "Editing foo.rs..."
        );
        assert_eq!(
            summarize_work_group(&[WorkGroupStepMeta::thought(true)], true),
            "Thinking..."
        );
    }

    #[test]
    fn generic_title_detection_and_path_target_cleaning_handle_prefixes_and_paths() {
        assert!(is_generic_tool_title(""));
        assert!(is_generic_tool_title("  run_command  "));
        assert!(is_generic_tool_title("Replace_File_Content"));
        assert!(!is_generic_tool_title("Run cargo test"));
        assert!(!is_generic_tool_title("Edit crates/app/src/main.rs"));

        assert_eq!(
            clean_path_target("Read /Users/dev/repo/src/lib.rs", READ_TITLE_PREFIXES),
            "src/lib.rs"
        );
        assert_eq!(
            clean_path_target("Edited C:\\repo\\src\\main.rs", EDIT_TITLE_PREFIXES),
            "src/main.rs"
        );
        assert_eq!(
            clean_path_target("Read workspace config", READ_TITLE_PREFIXES),
            "workspace config"
        );
    }

    #[test]
    fn normalized_input_summary_and_progress_fields_take_precedence() {
        let mut tool = ToolCallItem {
            id: TranscriptItemId::from("tc-norm"),
            turn: 1,
            tool_call_id: ToolCallId::from("call-norm"),
            name: "run_command".to_string(),
            title: "run_command".to_string(),
            tool_type: ToolCallType::Other,
            status: ToolCallStatus::Completed,
            locations: Vec::new(),
            diffs: None,
            images: None,
            html_render: None,
            input_text: Some(r#"{"raw":"fallback"}"#.to_string()),
            output_text: None,
            exit_code: None,
            input_summary: Some("Normalized target summary".to_string()),
            local_image_paths: None,
            mcp_target: None,
            is_internal_progress: true,
            focus_label: Some("Auditing workspace".to_string()),
            created_at_ms: 1,
        };

        assert_eq!(tool_preview_label(&tool), "Normalized target summary");
        assert_eq!(compact_tool_label(&tool), "Normalized target summary");
        assert!(is_internal_progress_tool(&tool));
        assert_eq!(
            extract_focus_label(&tool).as_deref(),
            Some("Auditing workspace")
        );

        tool.title = "Run workspace checks".to_string();
        assert_eq!(compact_tool_label(&tool), "Run workspace checks");

        tool.title = "search".to_string();
        tool.name = "search".to_string();
        tool.input_summary = Some("AuthService".to_string());
        assert_eq!(compact_tool_label(&tool), "AuthService");

        tool.is_internal_progress = false;
        tool.focus_label = None;
        assert!(!is_internal_progress_tool(&tool));
        assert_eq!(extract_focus_label(&tool), None);
    }
}
