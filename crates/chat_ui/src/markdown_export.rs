//! Formats a full conversation transcript into portable Markdown with safe code fences,
//! collapsible thinking/tool sections, unified file diffs, and sanitized export filenames.

use std::fmt::Write as _;

use nmd_base::format::format_elapsed_duration_ms;
use nmd_base::utils::safe_markdown_fence as safe_fence;
use nmd_chat_core::{format_async_question_reply_display, parse_async_question_reply_message};
use nmd_protocol::chat::{
    NoticeLevel, NoticeType, QuestionAnswerOutcome, SubagentItem, SubagentStatus, ToolCallItem,
    ToolCallStatus, TranscriptItem,
};

use crate::{compute_tool_diff_summary, format_compact_tokens};

const MAX_FILENAME_CHARS: usize = 80;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatExportMetadata {
    pub title: String,
    pub workspace_name: Option<String>,
    pub cwd: Option<String>,
    pub provider_name: Option<String>,
    pub exported_at_ms: u64,
}

/// Converts a conversation title into a safe `.md` filename across macOS, Windows, and Linux.
pub fn sanitize_export_filename(title: &str) -> String {
    let trimmed = title.trim();

    let without_ext =
        if trimmed.len() >= 3 && trimmed[trimmed.len() - 3..].eq_ignore_ascii_case(".md") {
            &trimmed[..trimmed.len() - 3]
        } else {
            trimmed
        };

    let mut slug = String::with_capacity(without_ext.len().min(MAX_FILENAME_CHARS));
    let mut prev_sep = true;
    let mut count = 0usize;

    for ch in without_ext.chars() {
        let is_invalid =
            ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|');

        if is_invalid || ch.is_whitespace() || ch == '-' {
            if !prev_sep && count < MAX_FILENAME_CHARS {
                slug.push('-');

                count += 1;
                prev_sep = true;
            }
        } else if count < MAX_FILENAME_CHARS {
            slug.push(ch);

            count += 1;
            prev_sep = false;
        }
    }

    let cleaned = slug.trim_matches(|ch| ch == '-' || ch == '.');

    if cleaned.is_empty() {
        "conversation.md".to_string()
    } else {
        format!("{cleaned}.md")
    }
}

/// Renders a conversation's metadata and full transcript items into a portable Markdown document.
pub fn format_chat_as_markdown(meta: &ChatExportMetadata, items: &[TranscriptItem]) -> String {
    let mut out = String::with_capacity(items.len().saturating_mul(256) + 256);

    let title = if meta.title.trim().is_empty() {
        "Untitled Conversation"
    } else {
        meta.title.trim()
    };

    let _ = writeln!(out, "# {title}\n");

    let mut wrote_meta = false;

    if let Some(ws) = meta
        .workspace_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let _ = writeln!(out, "- **Workspace:** {ws}");

        wrote_meta = true;
    }

    if let Some(cwd) = meta.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let _ = writeln!(out, "- **Directory:** `{cwd}`");

        wrote_meta = true;
    }

    if let Some(provider) = meta
        .provider_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let _ = writeln!(out, "- **Provider:** {provider}");

        wrote_meta = true;
    }

    if meta.exported_at_ms > 0
        && let Some(formatted) = format_utc_timestamp(meta.exported_at_ms)
    {
        let _ = writeln!(out, "- **Exported:** {formatted}");

        wrote_meta = true;
    }

    if wrote_meta {
        out.push('\n');
    }

    let mut current_turn: Option<u32> = None;
    let mut emitted_assistant_heading_for_turn: Option<u32> = None;
    let mut wrote_any_item = false;

    for item in items {
        let item_turn = item.turn();

        if wrote_any_item
            && let Some(prev_turn) = current_turn
            && item_turn != prev_turn
            && !matches!(item, TranscriptItem::TurnStatus(_))
        {
            out.push_str("---\n\n");

            emitted_assistant_heading_for_turn = None;
        }

        match item {
            TranscriptItem::UserMessage(user) => {
                current_turn = Some(user.turn);
                emitted_assistant_heading_for_turn = None;
                wrote_any_item = true;

                out.push_str("## User\n\n");

                if let Some(refs) = user.references.as_ref()
                    && !refs.is_empty()
                {
                    let formatted_refs: Vec<String> = refs
                        .iter()
                        .map(|entry| format!("`{}`", entry.relative_path))
                        .collect();

                    let _ = writeln!(out, "> References: {}\n", formatted_refs.join(", "));
                }

                if !user.attachments.is_empty() {
                    let count = user.attachments.len();

                    let noun = if count == 1 { "image" } else { "images" };

                    let _ = writeln!(out, "> Attachments: {count} {noun}\n");
                }

                let body = user.text.trim();

                if !body.is_empty() {
                    if let Some(replies) = parse_async_question_reply_message(body) {
                        out.push_str(&format_async_question_reply_display(&replies));
                        out.push_str("\n\n");
                    } else {
                        out.push_str(body);
                        out.push_str("\n\n");
                    }
                }
            }
            TranscriptItem::Thought(thought) => {
                let body = thought.text.trim();

                if body.is_empty() {
                    continue;
                }

                current_turn = Some(thought.turn);
                wrote_any_item = true;

                out.push_str("<details>\n<summary>Thinking</summary>\n\n");
                out.push_str(body);
                out.push_str("\n\n</details>\n\n");
            }
            TranscriptItem::ToolCall(tool) => {
                current_turn = Some(tool.turn);
                wrote_any_item = true;

                append_tool_call_markdown(&mut out, tool);
            }
            TranscriptItem::QuestionAnswer(qa) => {
                current_turn = Some(qa.turn);
                wrote_any_item = true;

                let label = qa
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Prompt");

                let outcome = match qa.outcome {
                    QuestionAnswerOutcome::Answered => "Answered",
                    QuestionAnswerOutcome::Accepted => "Accepted",
                    QuestionAnswerOutcome::Declined => "Declined",
                    QuestionAnswerOutcome::Cancelled => "Cancelled",
                };

                let _ = writeln!(out, "> **{label}** ({outcome})");

                for entry in &qa.entries {
                    let answer = if entry.skipped == Some(true) {
                        "_skipped_"
                    } else {
                        entry.answer.trim()
                    };

                    let _ = writeln!(out, "> - {}: {}", entry.question.trim(), answer);
                }

                if let Some(url) = qa.url.as_deref().filter(|s| !s.is_empty()) {
                    let _ = writeln!(out, "> - URL: {url}");
                }

                out.push('\n');
            }
            TranscriptItem::AssistantMessage(msg) => {
                let body = msg.text.trim();
                let image_count = msg.images.as_ref().map_or(0, Vec::len);

                if body.is_empty() && image_count == 0 {
                    continue;
                }

                current_turn = Some(msg.turn);
                wrote_any_item = true;

                if emitted_assistant_heading_for_turn != Some(msg.turn) {
                    out.push_str("## Assistant\n\n");

                    emitted_assistant_heading_for_turn = Some(msg.turn);
                }

                if !body.is_empty() {
                    out.push_str(body);
                    out.push_str("\n\n");
                }

                if image_count > 0 {
                    let noun = if image_count == 1 { "image" } else { "images" };

                    let _ = writeln!(out, "> Generated {image_count} {noun}\n");
                }
            }
            TranscriptItem::Notice(notice) => {
                if notice.notice_type == NoticeType::ContextCompacted {
                    current_turn = Some(notice.turn);
                    wrote_any_item = true;

                    let _ = writeln!(out, "---\n\n*Conversation compacted*\n\n---\n");

                    continue;
                }

                let body = notice.message.trim();

                if body.is_empty() {
                    continue;
                }

                current_turn = Some(notice.turn);
                wrote_any_item = true;

                let prefix = match notice.level {
                    NoticeLevel::Error => "Error",
                    NoticeLevel::Warning => "Warning",
                    NoticeLevel::Info => "Note",
                };

                let _ = writeln!(out, "> **{prefix}:** {body}\n");
            }
            TranscriptItem::Subagent(sub) => {
                current_turn = Some(sub.summary.turn);
                wrote_any_item = true;

                append_subagent_markdown(&mut out, sub);
            }
            TranscriptItem::Artifact(artifact) => {
                current_turn = Some(artifact.turn);
                wrote_any_item = true;

                let _ = writeln!(out, "> **Artifact:** {}", artifact.title);

                if let Some(summary) = artifact
                    .summary
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let _ = writeln!(out, "> {summary}");
                }

                out.push('\n');
            }
            TranscriptItem::TurnStatus(_) | TranscriptItem::BackgroundTask(_) => {}
        }
    }

    while out.ends_with("\n\n") {
        out.pop();
    }

    if !out.ends_with('\n') {
        out.push('\n');
    }

    out
}

fn append_tool_call_markdown(out: &mut String, tool: &ToolCallItem) {
    let label = if tool.title.trim().is_empty() {
        tool.name.trim()
    } else {
        tool.title.trim()
    };

    let status = match tool.status {
        ToolCallStatus::Pending => "pending",
        ToolCallStatus::InProgress => "running",
        ToolCallStatus::Completed => "completed",
        ToolCallStatus::Failed => "failed",
        ToolCallStatus::Cancelled => "cancelled",
    };

    let escaped_label = escape_html_summary(label);

    let _ = writeln!(
        out,
        "<details>\n<summary>Tool: {escaped_label} ({status})</summary>\n"
    );

    if !tool.locations.is_empty() {
        let paths: Vec<String> = tool
            .locations
            .iter()
            .map(|loc| match loc.line {
                Some(line) => format!("`{}:{line}`", loc.path),
                None => format!("`{}`", loc.path),
            })
            .collect();

        let _ = writeln!(out, "Files: {}\n", paths.join(", "));
    }

    if let Some(code) = tool.exit_code
        && code != 0
    {
        let _ = writeln!(out, "Exit code: `{code}`\n");
    }

    if let Some(input) = tool
        .input_text
        .as_deref()
        .map(str::trim_end)
        .filter(|s| !s.is_empty())
    {
        append_fenced_block(out, "", input);
    }

    if let Some(output) = tool
        .output_text
        .as_deref()
        .map(str::trim_end)
        .filter(|s| !s.is_empty())
    {
        append_fenced_block(out, "", output);
    }

    if let Some(diffs) = tool.diffs.as_ref() {
        for diff in diffs {
            let summary = compute_tool_diff_summary(diff);
            let patch = summary.to_unified_patch();

            if !patch.trim().is_empty() {
                append_fenced_block(out, "diff", patch.trim_end());
            }
        }
    }

    out.push_str("</details>\n\n");
}

fn append_fenced_block(out: &mut String, language: &str, body: &str) {
    let fence = safe_fence(body);

    let _ = writeln!(out, "{fence}{language}");

    out.push_str(body);

    if !body.ends_with('\n') {
        out.push('\n');
    }

    let _ = writeln!(out, "{fence}\n");
}

fn escape_html_summary(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn format_utc_timestamp(timestamp_ms: u64) -> Option<String> {
    let total_secs = i64::try_from(timestamp_ms / 1_000).ok()?;
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);

    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;

    Some(format!(
        "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC"
    ))
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;

    let m = if mp < 10 { mp + 3 } else { mp - 9 };

    let year = y + i64::from(m <= 2);

    (year, m as u32, d as u32)
}

fn append_subagent_markdown(out: &mut String, sub: &SubagentItem) {
    let summary = &sub.summary;

    let label = if summary.label.trim().is_empty() {
        "Subagent"
    } else {
        summary.label.trim()
    };

    let status_text = match summary.status {
        SubagentStatus::Pending => "pending",
        SubagentStatus::Running => "running",
        SubagentStatus::Idle => "idle",
        SubagentStatus::Completed => "completed",
        SubagentStatus::Failed => "failed",
        SubagentStatus::Stopped => "stopped",
        SubagentStatus::Unknown => "unknown",
    };

    let mut meta_parts = vec![status_text.to_string()];

    if summary.started_at_ms > 0
        && let Some(settled) = summary
            .settled_at_ms
            .filter(|&ts| ts >= summary.started_at_ms)
    {
        let duration_ms = settled.saturating_sub(summary.started_at_ms);

        if duration_ms >= 100 {
            meta_parts.push(format_elapsed_duration_ms(duration_ms));
        }
    }

    if let Some(tokens) = summary.tokens.filter(|&count| count > 0) {
        meta_parts.push(format!("{} tokens", format_compact_tokens(tokens)));
    }

    let type_suffix = summary
        .agent_type
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case(label))
        .map(|value| format!(" [{value}]"))
        .unwrap_or_default();

    let _ = writeln!(
        out,
        "> **Subagent: {label}**{type_suffix} ({})",
        meta_parts.join(", ")
    );

    if let Some(error) = summary
        .error
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        for line in error.lines() {
            let trimmed = line.trim();

            if !trimmed.is_empty() {
                let _ = writeln!(out, "> Error: {trimmed}");
            }
        }
    } else if let Some(message) = summary
        .last_message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        for line in message.lines() {
            let _ = writeln!(out, "> {line}");
        }
    }

    out.push('\n');
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{BlobId, SubagentId, ToolCallId, TranscriptItemId};
    use nmd_protocol::chat::{
        AssistantMessageItem, BlobRef, FileReference, FileReferenceType, NoticeItem, NoticeLevel,
        NoticeType, QuestionAnswerItem, QuestionAnswerOutcome, QuestionAnswerReceiptEntry,
        QuestionAnswerRequestType, SubagentItem, SubagentStatus, SubagentSummary, ThoughtItem,
        ToolCallItem, ToolCallStatus, ToolCallType, ToolDiff, ToolDiffChangeType, ToolLocation,
        TranscriptItem, UserMessageItem,
    };

    use super::{ChatExportMetadata, format_chat_as_markdown, sanitize_export_filename};

    #[test]
    fn sanitize_filename_handles_invalid_chars_extension_and_unicode() {
        assert_eq!(
            sanitize_export_filename("Fix auth/login: edge *case*?"),
            "Fix-auth-login-edge-case.md"
        );
        assert_eq!(
            sanitize_export_filename("AlreadyNamed.MD"),
            "AlreadyNamed.md"
        );
        assert_eq!(sanitize_export_filename("   ...///   "), "conversation.md");
        assert_eq!(
            sanitize_export_filename("流式渲染 优化"),
            "流式渲染-优化.md"
        );
    }

    #[test]
    fn format_markdown_renders_metadata_turns_tools_diffs_and_safe_fences() {
        let meta = ChatExportMetadata {
            title: "Refactor Auth".to_string(),
            workspace_name: Some("NiuMaDev".to_string()),
            cwd: Some("/Users/dev/projects/demo".to_string()),
            provider_name: Some("Claude Code".to_string()),
            exported_at_ms: 1_765_000_000_000,
        };

        let items = vec![
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u1"),
                turn: 1,
                text: "Check login.rs and fix the bug.".to_string(),
                attachments: vec![BlobRef {
                    blob_id: BlobId::from("b1"),
                    media_type: "image/png".to_string(),
                    byte_length: 128,
                }],
                references: Some(vec![FileReference {
                    relative_path: "src/login.rs".to_string(),
                    absolute_path: "/tmp/src/login.rs".to_string(),
                    reference_type: FileReferenceType::File,
                }]),
                created_at_ms: 1_000,
            })),
            TranscriptItem::Thought(Box::new(ThoughtItem {
                id: TranscriptItemId::from("th1"),
                turn: 1,
                text: "Let me inspect the token check.".to_string(),
                streaming: false,
                created_at_ms: 1_100,
            })),
            TranscriptItem::ToolCall(Box::new(ToolCallItem {
                id: TranscriptItemId::from("tc1"),
                turn: 1,
                tool_call_id: ToolCallId::from("call-1"),
                name: "edit".to_string(),
                title: "Edit <login.rs>".to_string(),
                tool_type: ToolCallType::Edit,
                status: ToolCallStatus::Completed,
                locations: vec![ToolLocation {
                    path: "src/login.rs".to_string(),
                    line: Some(42),
                }],
                diffs: Some(vec![ToolDiff {
                    path: "src/login.rs".to_string(),
                    old_text: Some("let ok = false;\n".to_string()),
                    new_text: "let ok = true;\n".to_string(),
                    change_type: Some(ToolDiffChangeType::Edited),
                    truncated: None,
                    precomputed: None,
                }]),
                images: None,
                html_render: None,
                input_text: None,
                output_text: Some("example:\n```rust\nfn main() {}\n```".to_string()),
                exit_code: Some(0),
                created_at_ms: 1_200,
            })),
            TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                id: TranscriptItemId::from("a1"),
                turn: 1,
                text: "Updated `src/login.rs` to validate tokens.".to_string(),
                images: None,
                async_questions: None,
                streaming: false,
                created_at_ms: 1_300,
            })),
            TranscriptItem::QuestionAnswer(Box::new(QuestionAnswerItem {
                id: TranscriptItemId::from("qa1"),
                turn: 2,
                request_type: QuestionAnswerRequestType::Form,
                title: Some("Deploy Target".to_string()),
                entries: vec![QuestionAnswerReceiptEntry {
                    question: "Environment".to_string(),
                    answer: "staging".to_string(),
                    skipped: None,
                }],
                outcome: QuestionAnswerOutcome::Answered,
                url: None,
                display_host: None,
                elicitation_id: None,
                completed_at_ms: Some(1_400),
                created_at_ms: 1_400,
            })),
            TranscriptItem::Notice(Box::new(NoticeItem {
                id: TranscriptItemId::from("n1"),
                turn: 2,
                level: NoticeLevel::Warning,
                notice_type: NoticeType::General,
                message: "Rate limit approaching".to_string(),
                created_at_ms: 1_500,
            })),
            TranscriptItem::Subagent(Box::new(SubagentItem {
                id: TranscriptItemId::from("sa-item-1"),
                summary: SubagentSummary {
                    subagent_id: SubagentId::from("sa-1"),
                    parent_subagent_id: None,
                    turn: 2,
                    label: "Codebase Explorer".to_string(),
                    agent_type: Some("Explore".to_string()),
                    model: Some("claude-sonnet".to_string()),
                    effort: None,
                    status: SubagentStatus::Completed,
                    started_at_ms: 1_500,
                    settled_at_ms: Some(4_500),
                    tokens: Some(1_250),
                    tool_count: Some(3),
                    current_operation: None,
                    last_message: Some("Found 2 matching auth handlers.".to_string()),
                    error: None,
                    is_background: false,
                    can_stop: false,
                    has_transcript: true,
                },
                created_at_ms: 1_500,
            })),
        ];

        let md = format_chat_as_markdown(&meta, &items);

        assert!(md.starts_with("# Refactor Auth\n\n"));
        assert!(md.contains("- **Workspace:** NiuMaDev"));
        assert!(md.contains("- **Provider:** Claude Code"));
        assert!(md.contains("UTC"));
        assert!(md.contains("## User"));
        assert!(md.contains("> References: `src/login.rs`"));
        assert!(md.contains("> Attachments: 1 image"));
        assert!(md.contains("<summary>Thinking</summary>"));
        assert!(md.contains("<summary>Tool: Edit &lt;login.rs&gt; (completed)</summary>"));
        assert!(md.contains("````\nexample:\n```rust\nfn main() {}\n```\n````"));
        assert!(md.contains("```diff\n--- a/src/login.rs\n+++ b/src/login.rs"));
        assert!(md.contains("## Assistant\n\nUpdated `src/login.rs`"));
        assert!(md.contains("---\n\n> **Deploy Target** (Answered)"));
        assert!(md.contains("> **Warning:** Rate limit approaching"));
        assert!(
            md.contains("> **Subagent: Codebase Explorer** [Explore] (completed, 3s, 1.3k tokens)")
        );
        assert!(md.contains("> Found 2 matching auth handlers."));
    }
}
