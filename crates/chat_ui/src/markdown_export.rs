//! Formats a full conversation transcript into portable Markdown with safe code fences,
//! collapsible thinking/tool sections, unified file diffs, and sanitized export filenames.

use std::fmt::Write as _;

use chrono::DateTime;
use nmd_base::format::format_elapsed_duration_ms;
use nmd_base::utils::safe_markdown_fence as safe_fence;
use nmd_chat_core::{
    format_async_question_reply_display, parse_user_message_async_question_replies,
};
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

fn non_empty_trimmed(opt: Option<&str>) -> Option<&str> {
    opt.map(str::trim).filter(|s| !s.is_empty())
}

fn plural_image(count: usize) -> &'static str {
    if count == 1 { "image" } else { "images" }
}

/// Converts a conversation title into a safe `.md` filename across macOS, Windows, and Linux.
pub fn sanitize_export_filename(title: &str) -> String {
    let trimmed = title.trim();

    let without_ext = if trimmed
        .as_bytes()
        .get(trimmed.len().saturating_sub(3)..)
        .is_some_and(|tail| tail.eq_ignore_ascii_case(b".md"))
    {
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
    let title = non_empty_trimmed(Some(&meta.title)).unwrap_or("Untitled Conversation");
    let _ = writeln!(out, "# {title}\n");
    let mut wrote_meta = false;

    for (label, value) in [
        (
            "Workspace",
            non_empty_trimmed(meta.workspace_name.as_deref()).map(str::to_string),
        ),
        (
            "Directory",
            non_empty_trimmed(meta.cwd.as_deref()).map(|cwd| format!("`{cwd}`")),
        ),
        (
            "Provider",
            non_empty_trimmed(meta.provider_name.as_deref()).map(str::to_string),
        ),
        (
            "Exported",
            (meta.exported_at_ms > 0)
                .then(|| format_utc_timestamp(meta.exported_at_ms))
                .flatten(),
        ),
    ] {
        if let Some(value) = value {
            let _ = writeln!(out, "- **{label}:** {value}");
            wrote_meta = true;
        }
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

        let emitted = match item {
            TranscriptItem::UserMessage(user) => {
                emitted_assistant_heading_for_turn = None;
                out.push_str("## User\n\n");

                if let Some(refs) = user.references.as_ref().filter(|r| !r.is_empty()) {
                    let formatted_refs: Vec<String> = refs
                        .iter()
                        .map(|entry| format!("`{}`", entry.relative_path))
                        .collect();
                    let _ = writeln!(out, "> References: {}\n", formatted_refs.join(", "));
                }

                if !user.attachments.is_empty() {
                    let count = user.attachments.len();
                    let _ = writeln!(out, "> Attachments: {count} {}\n", plural_image(count));
                }

                let body = user.text.trim();

                if let Some(replies) = parse_user_message_async_question_replies(user) {
                    out.push_str(&format_async_question_reply_display(&replies));
                    out.push_str("\n\n");
                } else if !body.is_empty() {
                    out.push_str(body);
                    out.push_str("\n\n");
                }

                true
            }
            TranscriptItem::Thought(thought) => {
                let body = thought.text.trim();

                if body.is_empty() {
                    false
                } else {
                    let _ = write!(
                        out,
                        "<details>\n<summary>Thinking</summary>\n\n{body}\n\n</details>\n\n"
                    );
                    true
                }
            }
            TranscriptItem::ToolCall(tool) => {
                append_tool_call_markdown(&mut out, tool);
                true
            }
            TranscriptItem::QuestionAnswer(qa) => {
                let label = non_empty_trimmed(qa.title.as_deref()).unwrap_or("Prompt");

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

                true
            }
            TranscriptItem::AssistantMessage(msg) => {
                let body = msg.text.trim();
                let image_count = msg.images.as_ref().map_or(0, Vec::len);

                if body.is_empty() && image_count == 0 {
                    false
                } else {
                    if emitted_assistant_heading_for_turn != Some(msg.turn) {
                        out.push_str("## Assistant\n\n");
                        emitted_assistant_heading_for_turn = Some(msg.turn);
                    }
                    if !body.is_empty() {
                        out.push_str(body);
                        out.push_str("\n\n");
                    }

                    if image_count > 0 {
                        let _ = writeln!(
                            out,
                            "> Generated {image_count} {}\n",
                            plural_image(image_count)
                        );
                    }

                    true
                }
            }
            TranscriptItem::Notice(notice) => {
                if notice.notice_type == NoticeType::ContextCompacted {
                    let _ = writeln!(out, "---\n\n*Conversation compacted*\n\n---\n");
                    true
                } else {
                    let body = notice.message.trim();

                    if body.is_empty() {
                        false
                    } else {
                        let prefix = match notice.level {
                            NoticeLevel::Error => "Error",
                            NoticeLevel::Warning => "Warning",
                            NoticeLevel::Info => "Note",
                        };

                        let _ = writeln!(out, "> **{prefix}:** {body}\n");

                        true
                    }
                }
            }
            TranscriptItem::Subagent(sub) => {
                append_subagent_markdown(&mut out, sub);
                true
            }
            TranscriptItem::Artifact(artifact) => {
                let _ = writeln!(out, "> **Artifact:** {}", artifact.title);
                if let Some(summary) = non_empty_trimmed(artifact.summary.as_deref()) {
                    let _ = writeln!(out, "> {summary}");
                }
                out.push('\n');
                true
            }
            TranscriptItem::TurnStatus(_) | TranscriptItem::BackgroundTask(_) => false,
        };

        if emitted {
            current_turn = Some(item_turn);
            wrote_any_item = true;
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
    let label = non_empty_trimmed(Some(&tool.title)).unwrap_or_else(|| tool.name.trim());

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

    if let Some(code) = tool.exit_code.filter(|&c| c != 0) {
        let _ = writeln!(out, "Exit code: `{code}`\n");
    }

    for text in [tool.input_text.as_deref(), tool.output_text.as_deref()] {
        if let Some(body) = text.map(str::trim_end).filter(|s| !s.is_empty()) {
            append_fenced_block(out, "", body);
        }
    }

    if let Some(diffs) = tool.diffs.as_ref() {
        for diff in diffs {
            let patch = compute_tool_diff_summary(diff).to_unified_patch();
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
    let dt = DateTime::from_timestamp_millis(i64::try_from(timestamp_ms).ok()?)?;
    Some(dt.format("%Y-%m-%d %H:%M UTC").to_string())
}

fn append_subagent_markdown(out: &mut String, sub: &SubagentItem) {
    let summary = &sub.summary;
    let label = non_empty_trimmed(Some(&summary.label)).unwrap_or("Subagent");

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

    let type_suffix = non_empty_trimmed(summary.agent_type.as_deref())
        .filter(|value| !value.eq_ignore_ascii_case(label))
        .map(|value| format!(" [{value}]"))
        .unwrap_or_default();

    let _ = writeln!(
        out,
        "> **Subagent: {label}**{type_suffix} ({})",
        meta_parts.join(", ")
    );

    if let Some(error) = non_empty_trimmed(summary.error.as_deref()) {
        for line in error.lines().map(str::trim).filter(|s| !s.is_empty()) {
            let _ = writeln!(out, "> Error: {line}");
        }
    } else if let Some(message) = non_empty_trimmed(summary.last_message.as_deref()) {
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
        for (input, expected) in [
            (
                "Fix auth/login: edge *case*?",
                "Fix-auth-login-edge-case.md",
            ),
            ("AlreadyNamed.MD", "AlreadyNamed.md"),
            ("   ...///   ", "conversation.md"),
            ("流式渲染 优化", "流式渲染-优化.md"),
        ] {
            assert_eq!(sanitize_export_filename(input), expected);
        }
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
                async_question_replies: None,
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
                input_summary: None,
                local_image_paths: None,
                mcp_target: None,
                is_internal_progress: false,
                focus_label: None,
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

        for expected in [
            "- **Workspace:** NiuMaDev",
            "- **Provider:** Claude Code",
            "UTC",
            "## User",
            "> References: `src/login.rs`",
            "> Attachments: 1 image",
            "<summary>Thinking</summary>",
            "<summary>Tool: Edit &lt;login.rs&gt; (completed)</summary>",
            "````\nexample:\n```rust\nfn main() {}\n```\n````",
            "```diff\n--- a/src/login.rs\n+++ b/src/login.rs",
            "## Assistant\n\nUpdated `src/login.rs`",
            "---\n\n> **Deploy Target** (Answered)",
            "> **Warning:** Rate limit approaching",
            "> **Subagent: Codebase Explorer** [Explore] (completed, 3s, 1.3k tokens)",
            "> Found 2 matching auth handlers.",
        ] {
            assert!(
                md.contains(expected),
                "missing expected markdown: {expected}"
            );
        }
    }
}
