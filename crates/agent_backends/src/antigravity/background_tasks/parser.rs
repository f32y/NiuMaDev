//! Stateless text parsers for Antigravity background task IDs, log paths, exit codes, and settlement notices.

use std::collections::HashSet;

use nmd_agent_core::normalize_common::{command_output_header_prefix, parse_exit_code_from_text};
use nmd_agent_core::utils::{extract_str_any, extract_str_ref_any};
use nmd_base::format::truncate_chars_ascii_ellipsis;
use nmd_protocol::chat::{BackgroundTaskStatus, ToolCallStatus};
use serde_json::{Map, Value};

use crate::antigravity::background_tasks::MAX_ANNOUNCEMENT_LINES;

const MAX_SETTLEMENT_PREVIEW_CHARS: usize = 4096;

const BG_ANNOUNCEMENT_PHRASES: &[&str] = &[
    "running as a background task",
    "running in the background",
    "running in background",
    "continuing in the background",
    "continuing running in the background",
    "continues in the background",
    "continues running in the background",
    "daemon started",
];

const CODE_LINE_PREFIXES: &[&str] = &[
    "let ", "const ", "var ", "fn ", "pub ", "assert", "format!", "json!", "expect(", "return ",
];

const TASK_LOG_PATH_MARKERS: &[&str] = &[".system_generated/tasks/", ".system_generated\\tasks\\"];

const TERMINAL_STATUS_WORDS: &[&str] = &[
    "finished",
    "completed",
    "stopped",
    "killed",
    "exited",
    "failed",
    "canceled",
    "cancelled",
    "terminated",
    "done",
];

const EMPTY_TASK_LIST_PHRASES: &[&str] = &[
    "0 background task",
    "no running",
    "no active background",
    "no background task",
];

const STOPPED_WORDS: &[&str] = &["stopped", "killed", "cancelled", "canceled", "terminated"];
const FAILED_WORDS: &[&str] = &["failed", "error"];
const SETTLEMENT_BODY_PREFIXES: &[&str] = &["with result:", "with output:", "with error:"];
const MESSAGE_BOUNDARY_MARKERS: &[&str] = &["</system_message>", "\n[message]"];

const SETTLEMENT_VERBS: &[(&str, Option<BackgroundTaskStatus>)] = &[
    ("finished", None),
    ("completed", None),
    ("exited", None),
    ("succeeded", Some(BackgroundTaskStatus::Completed)),
    ("ended", None),
    ("was canceled", Some(BackgroundTaskStatus::Stopped)),
    ("was cancelled", Some(BackgroundTaskStatus::Stopped)),
    ("was killed", Some(BackgroundTaskStatus::Stopped)),
    ("was stopped", Some(BackgroundTaskStatus::Stopped)),
    ("was terminated", Some(BackgroundTaskStatus::Stopped)),
    ("canceled", Some(BackgroundTaskStatus::Stopped)),
    ("cancelled", Some(BackgroundTaskStatus::Stopped)),
    ("killed", Some(BackgroundTaskStatus::Stopped)),
    ("stopped", Some(BackgroundTaskStatus::Stopped)),
    ("terminated", Some(BackgroundTaskStatus::Stopped)),
    ("failed", Some(BackgroundTaskStatus::Failed)),
    ("timed out", Some(BackgroundTaskStatus::Failed)),
];

pub(crate) struct ParsedTaskSettlement {
    pub(crate) task_id: String,
    pub(crate) status: BackgroundTaskStatus,
    pub(crate) exit_code: Option<i32>,
    pub(crate) output_preview: Option<String>,
    pub(crate) log_file_name: Option<String>,
}

pub(super) fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    haystack
        .to_ascii_lowercase()
        .contains(&needle.to_ascii_lowercase())
}

pub(crate) fn announcement_prefix(text: &str) -> &str {
    command_output_header_prefix(text)
}

/// Extracts only substantive command output from a background-task launch message, stripping
/// pure Antigravity launch boilerplate (`"Tool is running as a background task..."` /
/// `"Task logs are available at: ..."`).
pub(super) fn clean_launch_output_preview(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();

    if let Some(rest) = lower
        .starts_with("command output:")
        .then(|| &text["command output:".len()..])
        .or_else(|| {
            lower
                .find("\ncommand output:")
                .map(|idx| &text[idx + "\ncommand output:".len()..])
        })
    {
        let trimmed = rest.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }

    let prefix = announcement_prefix(text);

    if has_background_announcement_phrase(prefix)
        || contains_ascii_case_insensitive(prefix, "task logs are available at")
        || extract_validated_log_name(prefix).is_some()
    {
        return None;
    }

    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

// Real harness announcements begin with prose lines near the top of tool output,
// not line-numbered slices, diffs, JSON fields, or source statements.
fn is_announcement_prose_line(trimmed: &str) -> bool {
    if !trimmed
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_alphabetic())
    {
        return false;
    }

    let lower = trimmed.to_ascii_lowercase();
    !CODE_LINE_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

fn is_outside_quotes(prefix: &str) -> bool {
    let mut in_double = false;
    let mut in_single = false;
    let mut in_backtick = false;
    let mut escaped = false;
    let mut prev_alnum = false;
    let mut chars = prefix.chars().peekable();

    while let Some(ch) = chars.next() {
        if escaped {
            escaped = false;
            prev_alnum = false;
            continue;
        }

        if ch == '\\' && (in_double || in_single) {
            escaped = true;
            prev_alnum = false;
            continue;
        }

        match ch {
            '"' if !in_single && !in_backtick => in_double = !in_double,
            '\'' if !in_double && !in_backtick => {
                let next_alnum = chars.peek().is_some_and(char::is_ascii_alphanumeric);
                if !(prev_alnum && next_alnum) {
                    in_single = !in_single;
                }
            }
            '`' if !in_double && !in_single => in_backtick = !in_backtick,
            _ => {}
        }

        prev_alnum = ch.is_ascii_alphanumeric();
    }

    !in_double && !in_single && !in_backtick
}

fn announcement_prose_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(MAX_ANNOUNCEMENT_LINES)
        .filter(|line| is_announcement_prose_line(line))
}

fn line_has_unquoted_phrase(trimmed: &str, phrase: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    let mut offset = 0;

    while let Some(pos) = lower[offset..].find(phrase) {
        let abs = offset + pos;
        if trimmed.is_char_boundary(abs) && is_outside_quotes(&trimmed[..abs]) {
            return true;
        }
        offset = abs + phrase.len();
    }

    false
}

pub(crate) fn has_background_announcement_phrase(text: &str) -> bool {
    announcement_prose_lines(text).any(|trimmed| {
        BG_ANNOUNCEMENT_PHRASES
            .iter()
            .any(|phrase| line_has_unquoted_phrase(trimmed, phrase))
    })
}

pub(super) fn has_daemon_announcement_phrase(text: &str) -> bool {
    announcement_prose_lines(text)
        .any(|trimmed| line_has_unquoted_phrase(trimmed, "daemon started"))
}

fn is_valid_task_id_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '/' | '-')
}

fn take_task_id(text: &str) -> String {
    text.chars()
        .take_while(|ch| is_valid_task_id_char(*ch))
        .take(160)
        .collect()
}

pub(crate) fn extract_task_id_from_text(text: &str) -> Option<String> {
    for trimmed in announcement_prose_lines(text) {
        let lower = trimmed.to_ascii_lowercase();
        let bytes = lower.as_bytes();
        let mut offset = 0;

        while let Some(pos) = lower[offset..].find("task") {
            let abs = offset + pos;
            let prev_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();

            if prev_ok && trimmed.is_char_boundary(abs) && is_outside_quotes(&trimmed[..abs]) {
                let after_task = &trimmed[abs + 4..];

                // CamelCase identifiers such as `taskId:e` in source code must not match.
                let separated = after_task.strip_prefix('_').or_else(|| {
                    let rest = after_task.trim_start();
                    (rest.len() < after_task.len()).then_some(rest)
                });

                if let Some(rest) = separated
                    && rest.len() >= 2
                    && rest[..2].eq_ignore_ascii_case("id")
                    && let Some(after_sep) = rest[2..].trim_start().strip_prefix([':', '='])
                {
                    let candidate = take_task_id(after_sep.trim_start());
                    if !candidate.is_empty() {
                        return Some(candidate);
                    }
                }
            }

            offset = abs + 4;
        }
    }

    None
}

pub(super) fn extract_log_name_from_obj(obj: &Map<String, Value>) -> Option<String> {
    let candidate = extract_str_ref_any(obj, &["logFile", "outputFile"])?;
    is_valid_log_filename(candidate)
        .then(|| candidate.to_string())
        .or_else(|| extract_log_name_from_path(candidate))
}

fn is_valid_log_filename(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.ends_with(".log")
        && !name.contains("..")
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

fn extract_log_name_from_path(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();

    for marker in TASK_LOG_PATH_MARKERS {
        if let Some(idx) = lower.find(marker) {
            let candidate: String = text[idx + marker.len()..]
                .chars()
                .take_while(|ch| ch.is_ascii_alphanumeric() || matches!(*ch, '.' | '_' | '-'))
                .take(128)
                .collect();

            if is_valid_log_filename(&candidate) {
                return Some(candidate);
            }
        }
    }

    None
}

pub(super) fn extract_validated_log_name(text: &str) -> Option<String> {
    for trimmed in announcement_prose_lines(text) {
        let lower = trimmed.to_ascii_lowercase();

        for marker in TASK_LOG_PATH_MARKERS {
            if let Some(idx) = lower.find(marker)
                && trimmed.is_char_boundary(idx)
                && is_outside_quotes(&trimmed[..idx])
                && let Some(name) = extract_log_name_from_path(&trimmed[idx..])
            {
                return Some(name);
            }
        }
    }

    None
}

pub(super) fn parse_sync_exit_code(text: &str) -> Option<i32> {
    parse_exit_code_from_text(text)
}

pub(super) fn map_tool_status_to_task_status(
    status: Option<ToolCallStatus>,
    exit_code: Option<i32>,
) -> Option<BackgroundTaskStatus> {
    match status? {
        ToolCallStatus::Cancelled => Some(BackgroundTaskStatus::Stopped),
        ToolCallStatus::Failed => Some(BackgroundTaskStatus::Failed),
        ToolCallStatus::Completed if exit_code.is_some_and(|code| code != 0) => {
            Some(BackgroundTaskStatus::Failed)
        }
        ToolCallStatus::Completed => Some(BackgroundTaskStatus::Completed),
        ToolCallStatus::Pending | ToolCallStatus::InProgress => None,
    }
}

pub(super) fn has_terminal_status_word(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    TERMINAL_STATUS_WORDS
        .iter()
        .any(|word| contains_word(&lower, word))
}

pub(super) fn parse_running_task_ids_from_list(text: &str) -> Option<HashSet<String>> {
    let lower = text.to_ascii_lowercase();

    if EMPTY_TASK_LIST_PHRASES
        .iter()
        .any(|phrase| lower.contains(phrase))
    {
        return Some(HashSet::new());
    }

    let start = text.find('[')?;
    let end = text.rfind(']')?;

    if end < start {
        return None;
    }

    let parsed: Value = serde_json::from_str(&text[start..=end]).ok()?;
    let items = parsed.as_array()?;
    let mut running_ids = HashSet::with_capacity(items.len());

    for item in items {
        let obj = item.as_object()?;
        running_ids.insert(extract_str_any(obj, &["taskId", "task_id", "id"])?);
    }

    Some(running_ids)
}

fn contains_word(lower_text: &str, word: &str) -> bool {
    let bytes = lower_text.as_bytes();
    let mut offset = 0;

    while let Some(pos) = lower_text[offset..].find(word) {
        let abs = offset + pos;
        let end = abs + word.len();
        let start_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let end_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();

        if start_ok && end_ok {
            return true;
        }

        offset = abs + word.len();
    }

    false
}

pub(super) fn parse_completion_from_snippet(snippet: &str) -> (BackgroundTaskStatus, Option<i32>) {
    if let Some(code) = parse_sync_exit_code(snippet) {
        let status = if code == 0 {
            BackgroundTaskStatus::Completed
        } else {
            BackgroundTaskStatus::Failed
        };

        return (status, Some(code));
    }

    let lower = snippet.to_ascii_lowercase();

    if STOPPED_WORDS.iter().any(|word| contains_word(&lower, word)) {
        return (BackgroundTaskStatus::Stopped, None);
    }
    if FAILED_WORDS.iter().any(|word| contains_word(&lower, word)) {
        return (BackgroundTaskStatus::Failed, None);
    }

    (BackgroundTaskStatus::Completed, None)
}

fn match_settlement_verb(after_ws_lower: &str) -> Option<(usize, Option<BackgroundTaskStatus>)> {
    SETTLEMENT_VERBS.iter().find_map(|&(verb, forced)| {
        let rest = after_ws_lower.strip_prefix(verb)?;
        (rest.is_empty() || !rest.as_bytes()[0].is_ascii_alphanumeric())
            .then_some((verb.len(), forced))
    })
}

fn parse_u64_field(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(num) => num.as_u64(),
        Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn format_duration_seconds(total_secs: u64) -> String {
    match (total_secs / 3600, (total_secs % 3600) / 60, total_secs % 60) {
        (h, 0, _) if h > 0 => format!("{h}h"),
        (h, m, _) if h > 0 => format!("{h}h {m}m"),
        (0, m, 0) if m > 0 => format!("{m}m"),
        (0, m, s) if m > 0 => format!("{m}m {s}s"),
        (_, _, s) => format!("{s}s"),
    }
}

pub(super) fn is_one_shot_schedule_input(input_obj: Option<&Map<String, Value>>) -> bool {
    let Some(obj) = input_obj else {
        return false;
    };

    let has_duration = parse_u64_field(obj.get("DurationSeconds")).is_some();
    let has_cron = extract_str_ref_any(obj, &["CronExpression"]).is_some();

    (has_duration && !has_cron)
        || (has_cron && parse_u64_field(obj.get("MaxIterations")) == Some(1))
}

pub(super) fn format_schedule_summary(input_obj: Option<&Map<String, Value>>) -> Option<String> {
    let obj = input_obj?;
    let mut lines = Vec::new();

    if let Some(secs) = parse_u64_field(obj.get("DurationSeconds")) {
        let mut header = format!("Timer: {}", format_duration_seconds(secs));

        if let Some(cond) = extract_str_ref_any(obj, &["TimerCondition"])
            && !cond.eq_ignore_ascii_case("never")
        {
            header.push_str(&format!(" (cancel on: {cond})"));
        }

        lines.push(header);
    } else if let Some(cron) = extract_str_ref_any(obj, &["CronExpression"]) {
        let mut header = format!("Cron: {cron}");
        if let Some(max_iter) = parse_u64_field(obj.get("MaxIterations")) {
            header.push_str(&format!(" (max iterations: {max_iter})"));
        }
        lines.push(header);
    }

    if let Some(prompt) = extract_str_ref_any(obj, &["Prompt"]) {
        lines.push(format!("Prompt: {prompt}"));
    }

    (!lines.is_empty()).then(|| lines.join("\n"))
}

pub(super) fn is_still_running_notice(text: &str) -> bool {
    contains_ascii_case_insensitive(text, "still running")
}

pub(crate) fn extract_log_name_anywhere(text: &str) -> Option<String> {
    text.lines().find_map(extract_log_name_from_path)
}

fn clean_settlement_output_preview(raw_tail: &str) -> Option<String> {
    let mut body = raw_tail.trim_start();
    let lower = body.to_ascii_lowercase();

    for prefix in SETTLEMENT_BODY_PREFIXES {
        if lower.starts_with(prefix) && body.is_char_boundary(prefix.len()) {
            body = &body[prefix.len()..];
            break;
        }
    }

    let kept_lines: Vec<&str> = body
        .trim_start_matches([':', '.'])
        .trim()
        .lines()
        .filter(|line| {
            let trimmed = line.trim();
            !(trimmed
                .get(..4)
                .is_some_and(|head| head.eq_ignore_ascii_case("log:"))
                && extract_log_name_from_path(trimmed).is_some())
        })
        .collect();
    let cleaned = kept_lines.join("\n");
    let cleaned = cleaned.trim();

    (!cleaned.is_empty())
        .then(|| truncate_chars_ascii_ellipsis(cleaned, MAX_SETTLEMENT_PREVIEW_CHARS))
}

fn slice_until_message_boundary(text: &str) -> &str {
    let lower = text.to_ascii_lowercase();
    let mut end = text.len();

    for marker in MESSAGE_BOUNDARY_MARKERS {
        if let Some(pos) = lower.find(marker)
            && pos < end
            && text.is_char_boundary(pos)
        {
            end = pos;
        }
    }

    &text[..end]
}

pub(crate) fn parse_task_settlement_notifications(text: &str) -> Vec<ParsedTaskSettlement> {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut results = Vec::new();

    for (marker, require_quote) in [("task id ", false), ("task \"", true)] {
        let mut offset = 0;

        while let Some(pos) = lower[offset..].find(marker) {
            let abs = offset + pos;
            let prev_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
            offset = abs + marker.len();

            if !prev_ok {
                continue;
            }

            let after_prefix = &text[offset..];

            let unquoted = if require_quote {
                after_prefix
            } else {
                let trimmed = after_prefix.trim_start();
                trimmed.strip_prefix('"').unwrap_or(trimmed)
            };

            let task_id = take_task_id(unquoted);

            if task_id.is_empty() {
                continue;
            }

            let after_id = &unquoted[task_id.len()..];

            let after_quote = if require_quote {
                let Some(rest) = after_id.strip_prefix('"') else {
                    continue;
                };
                rest
            } else {
                after_id.strip_prefix('"').unwrap_or(after_id)
            };

            let after_ws = after_quote.trim_start();
            let after_ws_lower = after_ws.to_ascii_lowercase();

            let Some((matched_len, forced_status)) = match_settlement_verb(&after_ws_lower) else {
                continue;
            };

            let bounded_tail = slice_until_message_boundary(&after_ws[matched_len..]);
            let snippet: String = bounded_tail.chars().take(600).collect();

            let (status, exit_code) = match forced_status {
                Some(status) => (status, parse_sync_exit_code(&snippet)),
                None => parse_completion_from_snippet(&snippet),
            };

            results.push(ParsedTaskSettlement {
                task_id,
                status,
                exit_code,
                output_preview: clean_settlement_output_preview(bounded_tail),
                log_file_name: extract_log_name_anywhere(bounded_tail),
            });
        }
    }

    results
}

/// Parses Antigravity `[Message] ... sender=<task_id> ... content=<text>` system messages
/// emitted when scheduled timers or background tasks deliver a message to the parent session.
pub(super) fn parse_sender_message_notifications(text: &str) -> Vec<(String, String)> {
    let mut results = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut idx = 0;

    while idx < lines.len() {
        let trimmed = lines[idx].trim();

        let Some(sender_pos) = trimmed
            .starts_with("[Message]")
            .then(|| trimmed.find(" sender="))
            .flatten()
        else {
            idx += 1;
            continue;
        };

        let sender_id = take_task_id(&trimmed[sender_pos + " sender=".len()..]);

        if sender_id.is_empty() {
            idx += 1;
            continue;
        }

        let mut content_parts = Vec::new();

        if let Some(content_pos) = trimmed.find(" content=") {
            let first = trimmed[content_pos + " content=".len()..].trim();
            if !first.is_empty() {
                content_parts.push(first);
            }
        }

        idx += 1;

        while idx < lines.len() {
            let next_trimmed = lines[idx].trim();

            if next_trimmed.eq_ignore_ascii_case("</SYSTEM_MESSAGE>")
                || next_trimmed.starts_with("[Message]")
            {
                break;
            }

            content_parts.push(lines[idx]);
            idx += 1;
        }

        results.push((sender_id, content_parts.join("\n").trim().to_string()));
    }

    results
}
