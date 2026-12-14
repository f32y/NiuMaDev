//! Stateless text parsers for Antigravity background task IDs, log paths, exit codes, and settlement notices.

use std::collections::HashSet;

use nmd_protocol::chat::{BackgroundTaskStatus, ToolCallStatus};
use serde_json::{Map, Value};

use super::MAX_ANNOUNCEMENT_LINES;
use super::classify::non_empty_str;

pub(super) fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    haystack
        .to_ascii_lowercase()
        .contains(&needle.to_ascii_lowercase())
}

pub(super) fn announcement_prefix(text: &str) -> &str {
    let lower = text.to_ascii_lowercase();

    if lower.starts_with("command output:") {
        return "";
    }

    if let Some(idx) = lower.find("\ncommand output:") {
        return &text[..idx];
    }

    text
}

pub(super) const BG_ANNOUNCEMENT_PHRASES: &[&str] = &[
    "running as a background task",
    "running in the background",
    "running in background",
    "continuing in the background",
    "continuing running in the background",
    "continues in the background",
    "continues running in the background",
    "daemon started",
];

// Real harness announcements begin with prose lines near the top of tool output,
// not line-numbered slices, diffs, JSON fields, or source statements.
pub(super) fn is_announcement_prose_line(trimmed: &str) -> bool {
    let Some(first) = trimmed.chars().next() else {
        return false;
    };

    if !first.is_ascii_alphabetic() {
        return false;
    }

    let lower = trimmed.to_ascii_lowercase();

    ![
        "let ", "const ", "var ", "fn ", "pub ", "assert", "format!", "json!", "expect(", "return ",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

pub(super) fn is_outside_quotes(prefix: &str) -> bool {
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

pub(super) fn announcement_prose_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(MAX_ANNOUNCEMENT_LINES)
        .filter(|line| is_announcement_prose_line(line))
}

pub(super) fn line_has_unquoted_phrase(trimmed: &str, phrase: &str) -> bool {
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

pub(super) fn has_background_announcement_phrase(text: &str) -> bool {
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

pub(super) fn is_valid_task_id_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '/' | '-')
}

pub(super) fn extract_task_id_from_text(text: &str) -> Option<String> {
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
                {
                    let after_id = rest[2..].trim_start();

                    if let Some(after_sep) = after_id
                        .strip_prefix(':')
                        .or_else(|| after_id.strip_prefix('='))
                    {
                        let candidate: String = after_sep
                            .trim_start()
                            .chars()
                            .take_while(|ch| is_valid_task_id_char(*ch))
                            .take(160)
                            .collect();

                        if !candidate.is_empty() {
                            return Some(candidate);
                        }
                    }
                }
            }

            offset = abs + 4;
        }
    }

    None
}

pub(super) fn extract_log_name_from_obj(obj: &Map<String, Value>) -> Option<String> {
    let candidate =
        non_empty_str(obj.get("logFile")).or_else(|| non_empty_str(obj.get("outputFile")))?;

    if is_valid_log_filename(&candidate) {
        return Some(candidate);
    }

    extract_log_name_from_path(&candidate)
}

pub(super) fn is_valid_log_filename(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.ends_with(".log")
        && !name.contains("..")
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

pub(super) fn extract_log_name_from_path(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();

    for marker in [".system_generated/tasks/", ".system_generated\\tasks\\"] {
        if let Some(idx) = lower.find(marker) {
            let rest = &text[idx + marker.len()..];

            let candidate: String = rest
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

        for marker in [".system_generated/tasks/", ".system_generated\\tasks\\"] {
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
    let prefix = announcement_prefix(text);
    let lower = prefix.to_ascii_lowercase();

    for marker in [
        "command exited with code ",
        "command exited with status ",
        "process exited with code ",
        "exit code: ",
    ] {
        if let Some(idx) = lower.find(marker) {
            let rest = prefix[idx + marker.len()..].trim_start();

            let digits: String = rest
                .chars()
                .enumerate()
                .take_while(|(i, ch)| ch.is_ascii_digit() || (*i == 0 && *ch == '-'))
                .map(|(_, ch)| ch)
                .collect();

            if let Ok(code) = digits.parse::<i32>() {
                return Some(code);
            }
        }
    }

    None
}

pub(super) fn map_tool_status_to_task_status(
    status: Option<ToolCallStatus>,
    exit_code: Option<i32>,
) -> Option<BackgroundTaskStatus> {
    match status? {
        ToolCallStatus::Cancelled => Some(BackgroundTaskStatus::Stopped),
        ToolCallStatus::Failed => Some(BackgroundTaskStatus::Failed),
        ToolCallStatus::Completed => {
            if exit_code.is_some_and(|code| code != 0) {
                Some(BackgroundTaskStatus::Failed)
            } else {
                Some(BackgroundTaskStatus::Completed)
            }
        }
        ToolCallStatus::Pending | ToolCallStatus::InProgress => None,
    }
}

pub(super) fn has_terminal_status_word(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();

    [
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
    ]
    .iter()
    .any(|word| contains_word(&lower, word))
}

pub(super) fn parse_running_task_ids_from_list(text: &str) -> Option<HashSet<String>> {
    let lower = text.to_ascii_lowercase();

    if lower.contains("0 background task")
        || lower.contains("no running")
        || lower.contains("no active background")
        || lower.contains("no background task")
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

    if items.is_empty() {
        return Some(HashSet::new());
    }

    let mut running_ids = HashSet::new();

    for item in items {
        let obj = item.as_object()?;

        let id = non_empty_str(
            obj.get("taskId")
                .or_else(|| obj.get("task_id"))
                .or_else(|| obj.get("id")),
        )?;

        running_ids.insert(id);
    }

    Some(running_ids)
}

pub(super) fn contains_word(lower_text: &str, word: &str) -> bool {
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

    for word in ["stopped", "killed", "cancelled", "canceled", "terminated"] {
        if contains_word(&lower, word) {
            return (BackgroundTaskStatus::Stopped, None);
        }
    }

    for word in ["failed", "error"] {
        if contains_word(&lower, word) {
            return (BackgroundTaskStatus::Failed, None);
        }
    }

    (BackgroundTaskStatus::Completed, None)
}

pub(super) fn match_settlement_verb(
    after_ws_lower: &str,
) -> Option<(usize, Option<BackgroundTaskStatus>)> {
    for (verb, forced) in [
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
    ] {
        if let Some(rest) = after_ws_lower.strip_prefix(verb)
            && (rest.is_empty() || !rest.as_bytes()[0].is_ascii_alphanumeric())
        {
            return Some((verb.len(), forced));
        }
    }

    None
}

pub(super) const MAX_SETTLEMENT_PREVIEW_CHARS: usize = 4096;

pub(super) struct ParsedTaskSettlement {
    pub(super) task_id: String,
    pub(super) status: BackgroundTaskStatus,
    pub(super) exit_code: Option<i32>,
    pub(super) output_preview: Option<String>,
    pub(super) log_file_name: Option<String>,
}

pub(super) fn parse_u64_field(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(num) => num.as_u64(),
        Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
}

pub(super) fn format_duration_seconds(total_secs: u64) -> String {
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;

    if hours > 0 {
        if mins > 0 {
            format!("{hours}h {mins}m")
        } else {
            format!("{hours}h")
        }
    } else if mins > 0 {
        if secs > 0 {
            format!("{mins}m {secs}s")
        } else {
            format!("{mins}m")
        }
    } else {
        format!("{secs}s")
    }
}

pub(super) fn is_one_shot_schedule_input(input_obj: Option<&Map<String, Value>>) -> bool {
    let Some(obj) = input_obj else {
        return false;
    };

    let has_duration = parse_u64_field(obj.get("DurationSeconds")).is_some();
    let has_cron = non_empty_str(obj.get("CronExpression")).is_some();

    if has_duration && !has_cron {
        return true;
    }

    has_cron && parse_u64_field(obj.get("MaxIterations")) == Some(1)
}

pub(super) fn format_schedule_summary(input_obj: Option<&Map<String, Value>>) -> Option<String> {
    let obj = input_obj?;

    let mut lines = Vec::new();

    if let Some(secs) = parse_u64_field(obj.get("DurationSeconds")) {
        let mut header = format!("Timer: {}", format_duration_seconds(secs));

        if let Some(cond) = non_empty_str(obj.get("TimerCondition"))
            && !cond.eq_ignore_ascii_case("never")
        {
            header.push_str(&format!(" (cancel on: {cond})"));
        }

        lines.push(header);
    } else if let Some(cron) = non_empty_str(obj.get("CronExpression")) {
        let mut header = format!("Cron: {cron}");

        if let Some(max_iter) = parse_u64_field(obj.get("MaxIterations")) {
            header.push_str(&format!(" (max iterations: {max_iter})"));
        }

        lines.push(header);
    }

    if let Some(prompt) = non_empty_str(obj.get("Prompt")) {
        lines.push(format!("Prompt: {prompt}"));
    }

    (!lines.is_empty()).then(|| lines.join("\n"))
}

pub(super) fn is_still_running_notice(text: &str) -> bool {
    contains_ascii_case_insensitive(text, "still running")
}

pub(super) fn extract_log_name_anywhere(text: &str) -> Option<String> {
    for line in text.lines() {
        if let Some(name) = extract_log_name_from_path(line) {
            return Some(name);
        }
    }

    None
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();

    let preview: String = chars.by_ref().take(max_chars).collect();

    if chars.next().is_some() {
        format!("{preview}...")
    } else {
        preview
    }
}

fn clean_settlement_output_preview(raw_tail: &str) -> Option<String> {
    let mut body = raw_tail.trim_start();

    let lower = body.to_ascii_lowercase();

    for prefix in ["with result:", "with output:", "with error:"] {
        if lower.starts_with(prefix) && body.is_char_boundary(prefix.len()) {
            body = &body[prefix.len()..];

            break;
        }
    }

    body = body.trim_start_matches([':', '.']).trim();

    let kept_lines: Vec<&str> = body
        .lines()
        .filter(|line| {
            let trimmed = line.trim();
            let trimmed_lower = trimmed.to_ascii_lowercase();

            !(trimmed_lower.starts_with("log:") && extract_log_name_from_path(trimmed).is_some())
        })
        .collect();

    let cleaned = kept_lines.join("\n").trim().to_string();

    (!cleaned.is_empty()).then(|| truncate_preview(&cleaned, MAX_SETTLEMENT_PREVIEW_CHARS))
}

fn slice_until_message_boundary(text: &str) -> &str {
    let lower = text.to_ascii_lowercase();

    let mut end = text.len();

    for marker in ["</system_message>", "\n[message]"] {
        if let Some(pos) = lower.find(marker)
            && pos < end
            && text.is_char_boundary(pos)
        {
            end = pos;
        }
    }

    &text[..end]
}

pub(super) fn parse_task_settlement_notifications(text: &str) -> Vec<ParsedTaskSettlement> {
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

            let task_id: String = unquoted
                .chars()
                .take_while(|ch| is_valid_task_id_char(*ch))
                .take(160)
                .collect();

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

            let snippet_start = &after_ws[matched_len..];
            let bounded_tail = slice_until_message_boundary(snippet_start);
            let snippet: String = bounded_tail.chars().take(600).collect();

            let (status, exit_code) = match forced_status {
                Some(status) => (status, parse_sync_exit_code(&snippet)),
                None => parse_completion_from_snippet(&snippet),
            };

            let log_file_name = extract_log_name_anywhere(bounded_tail);
            let output_preview = clean_settlement_output_preview(bounded_tail);

            results.push(ParsedTaskSettlement {
                task_id,
                status,
                exit_code,
                output_preview,
                log_file_name,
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

        if !trimmed.starts_with("[Message]") {
            idx += 1;

            continue;
        }

        let Some(sender_pos) = trimmed.find(" sender=") else {
            idx += 1;

            continue;
        };

        let after_sender = &trimmed[sender_pos + " sender=".len()..];

        let sender_id: String = after_sender
            .chars()
            .take_while(|ch| is_valid_task_id_char(*ch))
            .take(160)
            .collect();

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

        let content = content_parts.join("\n").trim().to_string();

        results.push((sender_id, content));
    }

    results
}
