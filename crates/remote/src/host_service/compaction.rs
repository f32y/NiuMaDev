//! L1 transcript compaction and L2 on-demand detail extraction for remote v4 sessions.

use std::sync::Arc;

use nmd_base::format::truncate_utf8_bytes;
use nmd_chat::build_precomputed_tool_diff;
use nmd_chat_core::diff::infer_tool_diff_change_kind;
use nmd_protocol::chat::{
    ChatConfigOption, ChatDelta, ChatSnapshot, SlashCommand, SubagentViewSnapshot, ToolDiff,
    TranscriptItem, ViewOp, ViewSlots,
};
use nmd_remote_core::protocol::{RemoteItemDetailField, RemoteTranscriptItemDetail};
use nmd_storage::utils::sha256_hex;

/// Maximum inline byte length for `ToolCallItem` `input_text` / `output_text` in L1 payloads.
pub(crate) const L1_TOOL_TEXT_INLINE_MAX_BYTES: usize = 2 * 1024;

/// UTF-8 preview length kept inline when `ToolCallItem` input/output or settled `ThoughtItem` is omitted.
pub(crate) const L1_TEXT_PREVIEW_BYTES: usize = 512;

/// Maximum inline byte length for settled `ThoughtItem::text` in L1 payloads.
pub(crate) const L1_THOUGHT_INLINE_MAX_BYTES: usize = 512;

/// Maximum inline byte length for older settled `UserMessageItem::text` in L1 payloads.
pub(crate) const L1_USER_TEXT_INLINE_MAX_BYTES: usize = 4 * 1024;

/// UTF-8 preview length kept inline when an older settled `UserMessageItem` is omitted.
pub(crate) const L1_USER_TEXT_PREVIEW_BYTES: usize = 1024;

/// Maximum inline byte length for older settled `AssistantMessageItem::text` in L1 payloads.
pub(crate) const L1_ASSISTANT_TEXT_INLINE_MAX_BYTES: usize = 16 * 1024;

/// UTF-8 preview length kept inline when an older settled `AssistantMessageItem` is omitted.
pub(crate) const L1_ASSISTANT_TEXT_PREVIEW_BYTES: usize = 4 * 1024;

/// Number of most-recent items in a snapshot whose message text stays inline for zero-RTT initial read.
pub(crate) const L1_PROTECTED_TAIL_ITEMS: usize = 2;

/// Maximum inline byte length for `ViewSlots` `commands` + `config_options` choices before L2 deferral.
pub(crate) const L1_COMPOSER_META_INLINE_MAX_BYTES: usize = 2 * 1024;

/// Maximum inline byte length for `BackgroundTask` command/output_preview fields in `ViewSlots`.
pub(crate) const L1_BGTASK_SLOT_PREVIEW_BYTES: usize = 512;

/// Maximum inline estimated byte length for `PrecomputedToolDiff` hunks in L1 payloads.
pub(crate) const L1_DIFF_INLINE_MAX_BYTES: usize = 2 * 1024;

/// Computes a stable short digest over a chat's composer options and slash commands.
pub(crate) fn compute_composer_meta_hash(
    config_options: &[ChatConfigOption],
    commands: &[SlashCommand],
) -> String {
    let bytes = serde_json::to_vec(&(config_options, commands)).unwrap_or_default();
    let full = sha256_hex(&bytes);
    full[..16.min(full.len())].to_string()
}

/// Strips heavy static composer metadata and oversized background-task previews from `ViewSlots`
/// for L1 snapshot transfers while preserving current selections and digest for L2 caching.
pub(crate) fn compact_view_slots(slots: &mut ViewSlots) {
    if !slots.config_options.is_empty() || !slots.commands.is_empty() {
        let serialized_len = serde_json::to_vec(&(&slots.config_options, &slots.commands))
            .map_or(0, |buf| buf.len());
        let hash = compute_composer_meta_hash(&slots.config_options, &slots.commands);
        slots.composer_meta_hash = Some(hash);

        if serialized_len > L1_COMPOSER_META_INLINE_MAX_BYTES {
            slots.commands.clear();

            for opt in &mut slots.config_options {
                opt.options.clear();
            }

            slots.composer_meta_omitted = true;
        }
    }

    if let Some(tasks) = slots.background_tasks.as_mut() {
        for task in tasks {
            if let Some(preview) = task.output_preview.as_mut()
                && preview.len() > L1_BGTASK_SLOT_PREVIEW_BYTES
            {
                let cut = truncate_utf8_bytes(preview, L1_BGTASK_SLOT_PREVIEW_BYTES).len();
                preview.truncate(cut);
            }

            if let Some(command) = task.command.as_mut()
                && command.len() > L1_BGTASK_SLOT_PREVIEW_BYTES
            {
                let cut = truncate_utf8_bytes(command, L1_BGTASK_SLOT_PREVIEW_BYTES).len();
                command.truncate(cut);
            }
        }
    }
}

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
///
/// When `compact_message_text` is `true`, oversized settled `UserMessage` (> 4 KiB) and
/// `AssistantMessage` (> 16 KiB) bodies are also trimmed to previews with `text_omitted = true`.
pub(crate) fn compact_transcript_item_with_mode(
    item: &mut TranscriptItem,
    compact_message_text: bool,
) {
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
        TranscriptItem::UserMessage(msg)
            if compact_message_text && msg.text.len() > L1_USER_TEXT_INLINE_MAX_BYTES =>
        {
            msg.text_bytes = Some(msg.text.len() as u64);
            msg.text_omitted = true;
            let cut = truncate_utf8_bytes(&msg.text, L1_USER_TEXT_PREVIEW_BYTES).len();
            msg.text.truncate(cut);
        }
        TranscriptItem::AssistantMessage(msg)
            if compact_message_text
                && !msg.streaming
                && msg.text.len() > L1_ASSISTANT_TEXT_INLINE_MAX_BYTES =>
        {
            msg.text_bytes = Some(msg.text.len() as u64);
            msg.text_omitted = true;
            let cut = truncate_utf8_bytes(&msg.text, L1_ASSISTANT_TEXT_PREVIEW_BYTES).len();
            msg.text.truncate(cut);
        }
        _ => {}
    }
}

/// Compacts a single `TranscriptItem` into its L1 remote representation without trimming message text.
pub(crate) fn compact_transcript_item(item: &mut TranscriptItem) {
    compact_transcript_item_with_mode(item, false);
}

/// Compacts all items and heavy slots inside a `ChatSnapshot` into L1 form before remote transmission.
///
/// The most recent `L1_PROTECTED_TAIL_ITEMS` items keep full message bodies inline for zero-RTT rendering.
pub(crate) fn compact_chat_snapshot(snapshot: &mut ChatSnapshot) {
    let protected_start = snapshot.items.len().saturating_sub(L1_PROTECTED_TAIL_ITEMS);

    for (idx, item) in snapshot.items.iter_mut().enumerate() {
        compact_transcript_item_with_mode(item, idx < protected_start);
    }

    compact_view_slots(&mut snapshot.slots);
}

/// Compacts all items inside an older history page into L1 form (no tail protection needed).
pub(crate) fn compact_history_page_snapshot(snapshot: &mut ChatSnapshot) {
    for item in &mut snapshot.items {
        compact_transcript_item_with_mode(item, true);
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
                text: None,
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
                text: None,
            })
        }
        TranscriptItem::UserMessage(msg) => {
            let text = want(RemoteItemDetailField::Text).then(|| msg.text.clone());

            Some(RemoteTranscriptItemDetail {
                item_id: msg.id.clone(),
                input_text: None,
                output_text: None,
                diffs: None,
                thought_text: None,
                text,
            })
        }
        TranscriptItem::AssistantMessage(msg) => {
            let text = want(RemoteItemDetailField::Text).then(|| msg.text.clone());

            Some(RemoteTranscriptItemDetail {
                item_id: msg.id.clone(),
                input_text: None,
                output_text: None,
                diffs: None,
                thought_text: None,
                text,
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

    #[test]
    fn compact_snapshot_compacts_older_long_messages_and_protects_last_two_items() {
        use nmd_base::id::ChatId;
        use nmd_protocol::chat::{
            AssistantMessageItem, ChatSnapshot, UserMessageItem, ViewCursor, ViewSlots,
        };

        let long_user = "user-log-line\n".repeat(500);
        let long_assistant = "assistant-report-line\n".repeat(1200);

        let full_items = vec![
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u-old"),
                turn: 1,
                text: long_user.clone(),
                text_bytes: None,
                text_omitted: false,
                attachments: Vec::new(),
                references: None,
                async_question_replies: None,
                created_at_ms: 1,
            })),
            TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                id: TranscriptItemId::from("a-old"),
                turn: 1,
                text: long_assistant.clone(),
                text_bytes: None,
                text_omitted: false,
                images: None,
                async_questions: None,
                streaming: false,
                created_at_ms: 2,
            })),
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u-tail"),
                turn: 2,
                text: long_user.clone(),
                text_bytes: None,
                text_omitted: false,
                attachments: Vec::new(),
                references: None,
                async_question_replies: None,
                created_at_ms: 3,
            })),
            TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                id: TranscriptItemId::from("a-tail"),
                turn: 2,
                text: long_assistant.clone(),
                text_bytes: None,
                text_omitted: false,
                images: None,
                async_questions: None,
                streaming: false,
                created_at_ms: 4,
            })),
        ];

        let mut snap = ChatSnapshot {
            chat_id: ChatId::from("c-a1"),
            cursor: ViewCursor {
                revision: 1,
                start_index: 0,
                end_index: full_items.len(),
                total_items: full_items.len(),
            },
            items: full_items.clone(),
            slots: ViewSlots::default(),
        };

        compact_chat_snapshot(&mut snap);

        let TranscriptItem::UserMessage(u_old) = &snap.items[0] else {
            panic!("expected user message");
        };

        assert!(u_old.text_omitted);
        assert_eq!(u_old.text_bytes, Some(long_user.len() as u64));
        assert!(u_old.text.len() <= L1_USER_TEXT_PREVIEW_BYTES);

        let TranscriptItem::AssistantMessage(a_old) = &snap.items[1] else {
            panic!("expected assistant message");
        };

        assert!(a_old.text_omitted);
        assert_eq!(a_old.text_bytes, Some(long_assistant.len() as u64));
        assert!(a_old.text.len() <= L1_ASSISTANT_TEXT_PREVIEW_BYTES);

        // Tail 2 items stay inline for immediate reading.
        let TranscriptItem::UserMessage(u_tail) = &snap.items[2] else {
            panic!("expected tail user message");
        };

        assert!(!u_tail.text_omitted);
        assert_eq!(u_tail.text, long_user);

        let TranscriptItem::AssistantMessage(a_tail) = &snap.items[3] else {
            panic!("expected tail assistant message");
        };

        assert!(!a_tail.text_omitted);
        assert_eq!(a_tail.text, long_assistant);

        // L2 extraction returns the full text when requested with `Text`.
        let detail = extract_item_detail(&full_items[0], &[RemoteItemDetailField::Text]).unwrap();
        assert_eq!(detail.text.as_deref(), Some(long_user.as_str()));
    }

    #[test]
    fn compact_view_slots_strips_commands_and_large_config_choices_with_stable_hash() {
        use nmd_protocol::chat::{
            ChatConfigOption, ChatConfigOptionCategory, ChatConfigOptionType, ConfigSelectOption,
            SlashCommand, ViewSlots,
        };

        let mut slots = ViewSlots {
            commands: vec![SlashCommand::command("review", "Run code review")],
            config_options: vec![ChatConfigOption {
                id: "model".to_string(),
                name: "Model".to_string(),
                option_category: ChatConfigOptionCategory::Model,
                description: None,
                category: Some("model".to_string()),
                option_type: ChatConfigOptionType::Select,
                current_value: "claude-sonnet-4".to_string(),
                options: (0..40)
                    .map(|i| {
                        let mut opt = ConfigSelectOption::new(
                            format!("model-id-{i}"),
                            format!("Very Descriptive Model Variant {i}"),
                        );
                        opt.description = Some("Detailed model capability description".to_string());
                        opt
                    })
                    .collect(),
                presentation: None,
            }],
            ..ViewSlots::default()
        };

        let hash_before = compute_composer_meta_hash(&slots.config_options, &slots.commands);
        compact_view_slots(&mut slots);

        assert!(slots.composer_meta_omitted);
        assert_eq!(
            slots.composer_meta_hash.as_deref(),
            Some(hash_before.as_str())
        );
        assert!(slots.commands.is_empty());
        assert_eq!(slots.config_options.len(), 1);
        assert_eq!(slots.config_options[0].current_value, "claude-sonnet-4");
        assert!(slots.config_options[0].options.is_empty());
    }
}
