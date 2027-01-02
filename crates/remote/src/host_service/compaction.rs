//! L1 transcript compaction and L2 on-demand detail extraction for remote v4 sessions.

use std::sync::Arc;

use nmd_base::format::truncate_utf8_bytes;
use nmd_chat::build_precomputed_tool_diff;
use nmd_chat_core::diff::infer_tool_diff_change_kind;
use nmd_protocol::chat::{
    ChatDelta, ChatSnapshot, SubagentViewSnapshot, ToolDiff, TranscriptItem, ViewOp,
};
use nmd_remote_core::protocol::{RemoteItemDetailField, RemoteTranscriptItemDetail};

/// Maximum inline byte length for `ToolCallItem` `input_text` / `output_text` in L1 payloads.
pub(crate) const L1_TOOL_TEXT_INLINE_MAX_BYTES: usize = 2 * 1024;

/// UTF-8 preview length kept inline when `ToolCallItem` input/output or settled `ThoughtItem` is omitted.
pub(crate) const L1_TEXT_PREVIEW_BYTES: usize = 512;

/// Maximum inline byte length for settled `ThoughtItem::text` in L1 payloads.
pub(crate) const L1_THOUGHT_INLINE_MAX_BYTES: usize = 512;

/// Maximum inline estimated byte length for `PrecomputedToolDiff` hunks in L1 payloads.
pub(crate) const L1_DIFF_INLINE_MAX_BYTES: usize = 2 * 1024;

/// Ensures `diff.change_type` and `diff.precomputed` are populated using the shared diff builder.
pub(crate) fn ensure_precomputed_tool_diff(diff: &mut ToolDiff) {
    let change_kind = infer_tool_diff_change_kind(diff);

    if diff.change_type.is_none() {
        diff.change_type = Some(change_kind);
    }

    if diff.precomputed.is_some() {
        return;
    }

    let built = build_precomputed_tool_diff(
        diff.path.clone(),
        diff.old_text.as_deref(),
        &diff.new_text,
        diff.change_type,
        diff.truncated.unwrap_or(false),
    );
    diff.change_type = built.change_type;
    diff.truncated = built.truncated;
    diff.precomputed = built.precomputed;
}

/// Compacts one `ToolDiff` for L1 transfer: keeps counts/change type, drops raw old/new copies,
/// and strips large hunk arrays while setting `detail_omitted = true`.
pub(crate) fn compact_tool_diff(diff: &mut ToolDiff) {
    ensure_precomputed_tool_diff(diff);
    diff.old_text = None;
    diff.new_text.clear();

    if let Some(pre) = diff.precomputed.as_mut()
        && pre.estimated_bytes() > L1_DIFF_INLINE_MAX_BYTES
    {
        pre.hunks.clear();
        diff.detail_omitted = true;
    }
}

/// Prepares a full L2 `ToolDiff` response (with precomputed hunks, omitting raw full texts unless requested).
pub(crate) fn prepare_l2_tool_diff(diff: &ToolDiff, include_full_texts: bool) -> ToolDiff {
    let mut out = diff.clone();
    ensure_precomputed_tool_diff(&mut out);
    out.detail_omitted = false;

    if !include_full_texts {
        out.old_text = None;
        out.new_text.clear();
    }

    out
}

/// Compacts a single `TranscriptItem` into its L1 remote representation.
pub(crate) fn compact_transcript_item(item: &mut TranscriptItem) {
    match item {
        TranscriptItem::ToolCall(arc) => {
            let needs_input_compact = arc
                .input_text
                .as_deref()
                .is_some_and(|s| s.len() > L1_TOOL_TEXT_INLINE_MAX_BYTES);
            let needs_output_compact = arc
                .output_text
                .as_deref()
                .is_some_and(|s| s.len() > L1_TOOL_TEXT_INLINE_MAX_BYTES);

            let needs_diff_compact = arc.diffs.as_ref().is_some_and(|diffs| {
                diffs.iter().any(|d| {
                    d.old_text.is_some()
                        || !d.new_text.is_empty()
                        || d.precomputed.is_none()
                        || d.precomputed
                            .as_ref()
                            .is_some_and(|p| p.estimated_bytes() > L1_DIFF_INLINE_MAX_BYTES)
                })
            });

            if !needs_input_compact && !needs_output_compact && !needs_diff_compact {
                return;
            }

            let tool = Arc::make_mut(arc);

            if let Some(input) = tool.input_text.as_deref()
                && input.len() > L1_TOOL_TEXT_INLINE_MAX_BYTES
            {
                tool.input_bytes = Some(input.len() as u64);
                tool.input_omitted = true;
                let preview = truncate_utf8_bytes(input, L1_TEXT_PREVIEW_BYTES).to_string();
                tool.input_text = Some(Arc::from(preview));
            }

            if let Some(output) = tool.output_text.as_deref()
                && output.len() > L1_TOOL_TEXT_INLINE_MAX_BYTES
            {
                tool.output_bytes = Some(output.len() as u64);
                tool.output_omitted = true;
                let preview = truncate_utf8_bytes(output, L1_TEXT_PREVIEW_BYTES).to_string();
                tool.output_text = Some(Arc::from(preview));
            }

            if let Some(diffs) = tool.diffs.as_mut() {
                for diff in diffs {
                    compact_tool_diff(diff);
                }
            }
        }
        TranscriptItem::Thought(thought)
            if !thought.streaming && thought.text.len() > L1_THOUGHT_INLINE_MAX_BYTES =>
        {
            thought.text_bytes = Some(thought.text.len() as u64);
            thought.text_omitted = true;
            let cut = truncate_utf8_bytes(&thought.text, L1_TEXT_PREVIEW_BYTES).len();
            thought.text.truncate(cut);
        }
        _ => {}
    }
}

/// Compacts all items inside a `ChatSnapshot` into L1 form before remote transmission.
pub(crate) fn compact_chat_snapshot(snapshot: &mut ChatSnapshot) {
    for item in &mut snapshot.items {
        compact_transcript_item(item);
    }
}

/// Compacts spliced items inside a `ChatDelta` into L1 form before remote transmission.
pub(crate) fn compact_chat_delta(delta: &mut ChatDelta) {
    for op in &mut delta.ops {
        if let ViewOp::SpliceItems { items, .. } = op {
            for item in items {
                compact_transcript_item(item);
            }
        }
    }
}

/// Compacts all items inside a `SubagentViewSnapshot` into L1 form.
pub(crate) fn compact_subagent_snapshot(snapshot: &mut SubagentViewSnapshot) {
    compact_chat_snapshot(&mut snapshot.view);
}

/// Extracts requested L2 fields from a full host `TranscriptItem`.
///
/// An empty `fields` slice selects all available fields for the item kind.
pub(crate) fn extract_item_detail(
    item: &TranscriptItem,
    fields: &[RemoteItemDetailField],
) -> Option<RemoteTranscriptItemDetail> {
    let want_all = fields.is_empty();
    let want = |field: RemoteItemDetailField| want_all || fields.contains(&field);

    match item {
        TranscriptItem::ToolCall(tool) => {
            let input_text = want(RemoteItemDetailField::Input)
                .then(|| tool.input_text.clone())
                .flatten();
            let output_text = want(RemoteItemDetailField::Output)
                .then(|| tool.output_text.clone())
                .flatten();

            let diffs = want(RemoteItemDetailField::Diffs)
                .then(|| {
                    tool.diffs.as_ref().map(|list| {
                        list.iter()
                            .map(|d| prepare_l2_tool_diff(d, false))
                            .collect()
                    })
                })
                .flatten();

            Some(RemoteTranscriptItemDetail {
                item_id: tool.id.clone(),
                input_text,
                output_text,
                diffs,
                thought_text: None,
            })
        }
        TranscriptItem::Thought(thought) => {
            let thought_text = want(RemoteItemDetailField::Thought).then(|| thought.text.clone());

            Some(RemoteTranscriptItemDetail {
                item_id: thought.id.clone(),
                input_text: None,
                output_text: None,
                diffs: None,
                thought_text,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{ToolCallId, TranscriptItemId};
    use nmd_chat_core::diff::tool_diff_line_counts;
    use nmd_protocol::chat::{
        ThoughtItem, ToolCallItem, ToolCallStatus, ToolCallType, ToolDiffChangeType,
    };

    use super::*;

    #[test]
    fn compact_tool_call_strips_large_output_and_hunks_while_preserving_diff_counts() {
        let big_output = "output-line\n".repeat(400);
        let old_lines: Vec<String> = (1..=120).map(|i| format!("old line {i}")).collect();
        let new_lines: Vec<String> = (1..=120)
            .map(|i| format!("new line {i} with extra edited content"))
            .collect();

        let full_diff = ToolDiff {
            path: "src/huge.rs".to_string(),
            old_text: Some(old_lines.join("\n")),
            new_text: new_lines.join("\n"),
            change_type: Some(ToolDiffChangeType::Edited),
            truncated: None,
            precomputed: None,
            detail_omitted: false,
        };

        let mut item = TranscriptItem::ToolCall(Arc::new(ToolCallItem {
            id: TranscriptItemId::from("tc-big"),
            turn: 1,
            tool_call_id: ToolCallId::from("call-1"),
            name: "edit_file".to_string(),
            title: "Edit src/huge.rs".to_string(),
            tool_type: ToolCallType::Edit,
            status: ToolCallStatus::Completed,
            locations: Vec::new(),
            diffs: Some(vec![full_diff]),
            images: None,
            html_render: None,
            input_text: Some(Arc::from("x".repeat(3000))),
            input_bytes: None,
            input_omitted: false,
            output_text: Some(Arc::from(big_output.as_str())),
            output_bytes: None,
            output_omitted: false,
            exit_code: Some(0),
            input_summary: None,
            local_image_paths: None,
            mcp_target: None,
            is_internal_progress: false,
            focus_label: None,
            created_at_ms: 100,
        }));

        let full_json_len = serde_json::to_vec(&item).unwrap().len();
        compact_transcript_item(&mut item);
        let compact_json_len = serde_json::to_vec(&item).unwrap().len();

        assert!(
            compact_json_len * 5 < full_json_len,
            "L1 compaction should cut payload by >80% (full={full_json_len}, compact={compact_json_len})"
        );

        let TranscriptItem::ToolCall(tool) = &item else {
            panic!("expected tool call");
        };

        assert!(tool.input_omitted);
        assert_eq!(tool.input_bytes, Some(3000));
        assert!(tool.input_text.as_deref().unwrap().len() <= L1_TEXT_PREVIEW_BYTES);
        assert!(tool.output_omitted);
        assert_eq!(tool.output_bytes, Some(big_output.len() as u64));

        let diff = &tool.diffs.as_ref().unwrap()[0];
        assert!(diff.detail_omitted);
        assert!(diff.old_text.is_none());
        assert!(diff.new_text.is_empty());
        assert!(diff.precomputed.as_ref().unwrap().hunks.is_empty());
        assert_eq!(tool_diff_line_counts(diff), (120, 120));
    }

    #[test]
    fn compact_thought_leaves_streaming_untouched_and_compacts_settled() {
        let long_text = "reasoning step ".repeat(100);

        let mut streaming = TranscriptItem::Thought(Box::new(ThoughtItem {
            id: TranscriptItemId::from("th-live"),
            turn: 1,
            text: long_text.clone(),
            text_bytes: None,
            text_omitted: false,
            streaming: true,
            created_at_ms: 10,
        }));
        compact_transcript_item(&mut streaming);

        let TranscriptItem::Thought(th_live) = &streaming else {
            panic!("expected thought");
        };

        assert!(!th_live.text_omitted);
        assert_eq!(th_live.text, long_text);

        let mut settled = TranscriptItem::Thought(Box::new(ThoughtItem {
            id: TranscriptItemId::from("th-done"),
            turn: 1,
            text: long_text.clone(),
            text_bytes: None,
            text_omitted: false,
            streaming: false,
            created_at_ms: 10,
        }));
        compact_transcript_item(&mut settled);

        let TranscriptItem::Thought(th_done) = &settled else {
            panic!("expected thought");
        };

        assert!(th_done.text_omitted);
        assert_eq!(th_done.text_bytes, Some(long_text.len() as u64));
        assert!(th_done.text.len() <= L1_TEXT_PREVIEW_BYTES);
    }
}
