//! Isolated read-only compatibility decoders for persisted historical records written before
//! edge-normalized transcript metadata and structured async-question replies were introduced.

use nmd_protocol::chat::ToolCallItem;
use serde::Deserialize;

use crate::interactions::AsyncQuestionReplyEntry;
use crate::transcript::normalize_focus_label_text;

/// Open marker used by Codex contextual async-question reply blocks.
pub const ASYNC_QUESTION_REPLY_OPEN_TAG: &str = "<send_user_message_question_reply>";

/// Close marker used by Codex contextual async-question reply blocks.
pub const ASYNC_QUESTION_REPLY_CLOSE_TAG: &str = "</send_user_message_question_reply>";

const LEGACY_IMAGE_VIEW_TOOL_NAMES: &[&str] = &[
    "view_image",
    "read_image",
    "read_file",
    "read",
    "view_file",
    "read_media",
];

/// Parses a legacy `<send_user_message_question_reply>` user message block (supporting both
/// single object and JSON array payloads, optionally preceded by Codex's IDE context prefix).
pub fn parse_async_question_reply_message(text: &str) -> Option<Vec<AsyncQuestionReplyEntry>> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Replies {
        Many(Vec<AsyncQuestionReplyEntry>),
        One(AsyncQuestionReplyEntry),
    }

    let trimmed = text.trim();

    if !trimmed.ends_with(ASYNC_QUESTION_REPLY_CLOSE_TAG) {
        return None;
    }

    let body = if trimmed.starts_with("# Context from my IDE setup:\n") {
        trimmed
            .rsplit_once("\n## My request for Codex:\n")?
            .1
            .trim()
    } else {
        trimmed
    };

    let json = body
        .strip_prefix(ASYNC_QUESTION_REPLY_OPEN_TAG)?
        .strip_suffix(ASYNC_QUESTION_REPLY_CLOSE_TAG)?;

    let replies = match serde_json::from_str::<Replies>(json).ok()? {
        Replies::Many(list) => list,
        Replies::One(single) => vec![single],
    };

    (!replies.is_empty()).then_some(replies)
}

/// Returns whether `name` is a historical focus-update bookkeeping tool name.
pub fn is_legacy_focus_tool_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("update_focus")
}

/// Returns whether `name` is a historical internal progress bookkeeping tool name.
pub fn is_legacy_internal_progress_tool_name(name: &str) -> bool {
    is_legacy_focus_tool_name(name) || name.eq_ignore_ascii_case("update_steps")
}

/// Returns whether a persisted `ToolCallItem` without `is_internal_progress` set is a legacy
/// internal progress tool.
pub fn is_legacy_internal_progress_tool(tool: &ToolCallItem) -> bool {
    is_legacy_internal_progress_tool_name(&tool.name)
}

/// Extracts a single-line focus label from a legacy `update_focus` `ToolCallItem` without
/// parsing JSON on the UI thread.
pub fn extract_legacy_focus_label(tool: &ToolCallItem) -> Option<String> {
    if !is_legacy_focus_tool_name(&tool.name) {
        return None;
    }
    if let Some(title) = normalize_focus_label_text(&tool.title) {
        return Some(title);
    }

    let input = tool.input_text.as_deref()?.trim();

    if input.starts_with('{') {
        return None;
    }

    normalize_focus_label_text(input)
}

/// Returns whether `name` matches a legacy image-reading tool name when `local_image_paths`
/// was not populated at ingestion time.
pub fn is_legacy_image_viewer_tool_name(name: &str) -> bool {
    LEGACY_IMAGE_VIEW_TOOL_NAMES
        .iter()
        .any(|candidate| name.eq_ignore_ascii_case(candidate))
}

/// Returns whether `name` is a legacy subagent-spawning tool name persisted alongside
/// `TranscriptItem::Subagent` rows by older Antigravity or DSH runs.
pub fn is_legacy_subagent_spawn_tool_name(name: &str) -> bool {
    let trimmed = name.trim();
    let bare = trimmed.rsplit(':').next().unwrap_or(trimmed);

    bare.eq_ignore_ascii_case("invoke_subagent")
        || bare.eq_ignore_ascii_case("invoke subagent")
        || bare.eq_ignore_ascii_case("subagent")
        || bare.eq_ignore_ascii_case("subagent_fork")
        || bare.eq_ignore_ascii_case("spawn_subagent")
}

/// Returns whether a persisted `ToolCallItem` is a redundant legacy subagent-spawn call that
/// should be folded out of `WorkGroup` rows when the same turn already renders `Subagent` rows.
pub fn is_suppressed_legacy_subagent_tool(tool: &ToolCallItem, turn_has_subagent: bool) -> bool {
    turn_has_subagent
        && !tool.status.is_failed()
        && tool.diffs.as_deref().is_none_or(<[_]>::is_empty)
        && tool.images.as_deref().is_none_or(<[_]>::is_empty)
        && tool.html_render.is_none()
        && is_legacy_subagent_spawn_tool_name(&tool.name)
}
