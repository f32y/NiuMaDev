use std::rc::Rc;

use gpui::SharedString;
use nmd_base::id::{ChatId, HtmlRenderId, ToolCallId, TranscriptItemId};
use nmd_protocol::chat::{
    AssistantMessageItem, HtmlRenderRef, PlanStep, PlanStepStatus, ThoughtItem, ToolCallItem,
    ToolCallStatus, ToolCallType, ToolDiff, ToolDiffChangeType, ToolLocation, TranscriptItem,
    TurnOutcome, TurnStatusItem, UserMessageItem,
};

use super::{
    ForkBannerInfo, GrouperUpdate, PreparedRow, TranscriptGrouper, WorkGroupRow, WorkStep,
};
use crate::diff_stats::compute_tool_diff_summary;

#[test]
fn fast_update_streaming_thought_updates_tail_work_group_and_falls_back_on_headline_change() {
    let mut grouper = TranscriptGrouper::new();

    let user = TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: TranscriptItemId::from("u-1"),
        turn: 1,
        text: "Check it".to_string(),
        attachments: Vec::new(),
        references: None,
        created_at_ms: 1_000,
    }));

    let mut thought = ThoughtItem {
        id: TranscriptItemId::from("t-1"),
        turn: 1,
        text: "**Inspecting files**\nLooking at step 1".to_string(),
        streaming: true,
        created_at_ms: 1_100,
    };

    let items = vec![
        user.clone(),
        TranscriptItem::Thought(Box::new(thought.clone())),
    ];
    let _ = grouper.reconcile(&items, &[], true);
    assert_eq!(grouper.len(), 2);

    // Appending body text without changing the headline hits the O(1) fast path.
    thought.text.push_str(" and step 2");
    let update = grouper.try_fast_update_streaming_thought(&thought);
    assert_eq!(update, Some(GrouperUpdate::Remeasure(1..2)));

    let PreparedRow::WorkGroup(wg) = grouper.get(1).expect("work group").as_ref() else {
        panic!("expected WorkGroup row");
    };

    assert_eq!(wg.focus_label.as_ref(), "Inspecting files");

    let Some(WorkStep::Thought { text, .. }) =
        wg.semantic_groups.last().and_then(|g| g.steps.last())
    else {
        panic!("expected trailing Thought step");
    };

    assert_eq!(
        text.as_ref(),
        "**Inspecting files**\nLooking at step 1 and step 2"
    );

    // Changing the headline falls back cleanly to full reconciliation.
    thought.text = "**Updated headline**\nLooking at step 1 and step 2".to_string();
    assert_eq!(grouper.try_fast_update_streaming_thought(&thought), None);

    // Settled thoughts never use the streaming fast path.
    thought.streaming = false;
    assert_eq!(grouper.try_fast_update_streaming_thought(&thought), None);
}

#[test]
fn versioned_reconcile_and_preparsed_markdown_preserve_untouched_rows() {
    use std::rc::Rc;

    use nmd_protocol::chat::AssistantMessageItem;

    use super::preparse_transcript_markdown;

    let mut items = vec![
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u-1"),
            turn: 1,
            text: "First question".to_string(),
            attachments: Vec::new(),
            references: None,
            created_at_ms: 1_000,
        })),
        TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from("a-1"),
            turn: 1,
            text: "# Heading\n\nSettled **markdown** reply.".to_string(),
            images: None,
            async_questions: None,
            streaming: false,
            created_at_ms: 1_100,
        })),
    ];
    let mut preparsed = preparse_transcript_markdown(&items);

    let mut versions = vec![10u64, 20u64];
    let mut grouper = TranscriptGrouper::new();

    let _ = grouper.reconcile_with_versions_and_preparsed(
        &items,
        Some(&versions),
        Some(&mut preparsed),
        &[],
        None,
        &[],
        false,
        None,
    );

    assert!(
        preparsed.is_empty(),
        "preparsed assistant markdown entry should be consumed by grouper"
    );
    let first_user_row = Rc::clone(&grouper.rows()[0]);
    let first_assistant_row = Rc::clone(&grouper.rows()[1]);

    items.push(TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: TranscriptItemId::from("u-2"),
        turn: 2,
        text: "Follow up".to_string(),
        attachments: Vec::new(),
        references: None,
        created_at_ms: 2_000,
    })));

    versions.push(30u64);

    let _ = grouper.reconcile_with_versions_and_preparsed(
        &items,
        Some(&versions),
        None,
        &[],
        None,
        &[],
        false,
        None,
    );

    assert!(Rc::ptr_eq(&first_user_row, &grouper.rows()[0]));
    assert!(Rc::ptr_eq(&first_assistant_row, &grouper.rows()[1]));
}

#[test]
fn replacing_one_of_two_async_replies_with_plain_text_evicts_its_cached_answer() {
    use nmd_chat_core::{
        AsyncQuestionReplyEntry, async_question_item_id, format_async_question_reply_message,
    };

    let reply = |id: &str| {
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from(id),
            turn: 1,
            text: format_async_question_reply_message(&[AsyncQuestionReplyEntry {
                question_item_id: async_question_item_id(id, 0),
                question: "Which?".into(),
                answer: id.into(),
            }]),
            attachments: Vec::new(),
            references: None,
            created_at_ms: 1,
        }))
    };
    let mut items = [reply("first"), reply("second")];

    let mut grouper = TranscriptGrouper::new();
    grouper.reconcile(&items, &[], false);

    assert!(matches!(
        grouper.rows()[0].as_ref(),
        PreparedRow::QuestionAnswer(_)
    ));

    let TranscriptItem::UserMessage(first) = &mut items[0] else {
        unreachable!()
    };

    first.text = "plain replacement".into();
    grouper.reconcile(&items, &[], false);
    assert!(
        matches!(grouper.rows()[0].as_ref(), PreparedRow::UserMessage(msg) if msg.text.as_ref() == "plain replacement")
    );
    assert!(
        matches!(grouper.rows()[1].as_ref(), PreparedRow::QuestionAnswer(qa) if qa.entries[0].answer == "second")
    );
}

#[test]
fn async_question_reply_message_renders_as_qa_row_and_marks_assistant_answered() {
    use std::slice::from_ref;

    use nmd_chat_core::{
        AsyncQuestionReplyEntry, async_question_item_id, format_async_question_reply_message,
    };
    use nmd_protocol::chat::{
        AssistantMessageItem, AsyncQuestionAttachment, QuestionAnswerOutcome, QuestionField,
        QuestionFieldType,
    };

    let mut grouper = TranscriptGrouper::new();

    let question_msg = TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
        id: TranscriptItemId::from("a-q"),
        turn: 1,
        text: "Which environment?".to_string(),
        images: None,
        async_questions: Some(AsyncQuestionAttachment {
            message_id: "codex-call-1".to_string(),
            questions: vec![QuestionField {
                id: "q_0".to_string(),
                header: None,
                prompt: "Which environment?".to_string(),
                input_type: QuestionFieldType::Text,
                options: Vec::new(),
                required: true,
                allow_other: true,
                other_field_id: None,
                other_placeholder: None,
                default_value: None,
                min_length: None,
                min_items: None,
                max_items: None,
            }],
        }),
        streaming: false,
        created_at_ms: 1_000,
    }));
    let _ = grouper.reconcile(from_ref(&question_msg), &[], false);

    let initial_asst = grouper
        .rows()
        .iter()
        .find_map(|row| match row.as_ref() {
            PreparedRow::AssistantMarkdown(asst) => Some(asst),
            _ => None,
        })
        .expect("AssistantMarkdown row present");

    let aq = initial_asst
        .async_questions
        .as_ref()
        .expect("async questions meta");
    assert_eq!(aq.message_id.as_ref(), "codex-call-1");
    assert_eq!(aq.question_count, 1);
    assert!(!aq.answered);

    let reply_text = format_async_question_reply_message(&[AsyncQuestionReplyEntry {
        question_item_id: async_question_item_id("codex-call-1", 0),
        question: "Which environment?".to_string(),
        answer: "Staging".to_string(),
    }]);

    let reply_msg = TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: TranscriptItemId::from("u-reply"),
        turn: 2,
        text: reply_text,
        attachments: Vec::new(),
        references: None,
        created_at_ms: 2_000,
    }));
    let _ = grouper.reconcile(&[question_msg, reply_msg], &[], false);

    let updated_asst = grouper
        .rows()
        .iter()
        .find_map(|row| match row.as_ref() {
            PreparedRow::AssistantMarkdown(asst) => Some(asst),
            _ => None,
        })
        .expect("updated AssistantMarkdown row present");

    assert!(
        updated_asst
            .async_questions
            .as_ref()
            .expect("async questions meta")
            .answered,
        "assistant async question bar must flip to answered once reply arrives"
    );

    let qa = grouper
        .rows()
        .iter()
        .find_map(|row| match row.as_ref() {
            PreparedRow::QuestionAnswer(qa) => Some(qa),
            _ => None,
        })
        .expect("QuestionAnswer row for reply block");
    assert_eq!(qa.outcome, QuestionAnswerOutcome::Answered);
    assert_eq!(qa.entries.len(), 1);
    assert_eq!(qa.entries[0].question, "Which environment?");
    assert_eq!(qa.entries[0].answer, "Staging");
}

#[test]
fn assistant_parse_job_reuses_stable_prefix_and_handles_preview_and_footnotes() {
    use std::sync::Arc;

    use nmd_chat_core::{OUTLINE_PREVIEW_MAX_CHARS, format_assistant_reply_preview};
    use nmd_protocol::chat::AssistantMessageItem;

    use super::AssistantParseJob;
    use crate::markdown::MarkdownBlock;

    let mut msg = AssistantMessageItem {
        id: TranscriptItemId::from("a-stream"),
        turn: 1,
        text: "First paragraph intro.\n\n```rust\nfn part_one() {}\n".to_string(),
        images: None,
        async_questions: None,
        streaming: true,
        created_at_ms: 1_000,
    };
    let first = AssistantParseJob::prepare(&msg, 1, None).run();

    assert_eq!(first.stable_block_count, 1);
    assert_eq!(
        first.preview_text.as_deref(),
        format_assistant_reply_preview(&msg.text, OUTLINE_PREVIEW_MAX_CHARS).as_deref()
    );

    let first_stable_block = Arc::clone(&first.blocks[0]);
    let first_prefix = first.next_prefix.expect("streaming parse stores prefix");

    // Growing an unclosed code fence reuses the stabilized first paragraph pointer.
    msg.text.push_str("fn part_two() {}\n");
    let second = AssistantParseJob::prepare(&msg, 2, Some(&first_prefix)).run();
    assert_eq!(second.stable_block_count, 1);
    assert!(Arc::ptr_eq(&first_stable_block, &second.blocks[0]));

    // Closing the code fence and adding >240 chars of prose saturates the prefix preview.
    let long_prose = format!("\n{}\n\nTail note.", "word ".repeat(64));
    msg.text.push_str("```\n");
    msg.text.push_str(&long_prose);
    let second_prefix = second.next_prefix.expect("second streaming prefix");
    let third = AssistantParseJob::prepare(&msg, 3, Some(&second_prefix)).run();
    assert!(Arc::ptr_eq(&first_stable_block, &third.blocks[0]));
    let third_prefix = third.next_prefix.expect("third streaming prefix");
    assert!(third_prefix.preview_saturated);
    assert_eq!(
        third.preview_text.as_deref(),
        format_assistant_reply_preview(&msg.text, OUTLINE_PREVIEW_MAX_CHARS).as_deref()
    );

    // Finalizing without footnote markers in the prefix reuses stabilized blocks.
    msg.streaming = false;
    let settled = AssistantParseJob::prepare(&msg, 4, Some(&third_prefix)).run();
    assert!(!settled.streaming);
    assert!(settled.next_prefix.is_none());
    assert!(Arc::ptr_eq(&first_stable_block, &settled.blocks[0]));
    assert_eq!(
        settled.preview_text.as_deref(),
        format_assistant_reply_preview(&msg.text, OUTLINE_PREVIEW_MAX_CHARS).as_deref()
    );

    // Finalizing with a footnote marker in the stabilized prefix reparses the full text.
    let mut fn_msg = AssistantMessageItem {
        id: TranscriptItemId::from("a-fn"),
        turn: 2,
        text: "Reference[^1] here.\n\nDraft tail".to_string(),
        images: None,
        async_questions: None,
        streaming: true,
        created_at_ms: 2_000,
    };
    let fn_stream = AssistantParseJob::prepare(&fn_msg, 1, None).run();
    let fn_prefix = fn_stream.next_prefix.expect("footnote streaming prefix");
    assert!(fn_prefix.prefix_has_footnote_marker);

    fn_msg.text.push_str("\n\n[^1]: Resolved footnote body.");
    fn_msg.streaming = false;
    let fn_settled = AssistantParseJob::prepare(&fn_msg, 2, Some(&fn_prefix)).run();

    assert!(
        fn_settled.blocks.iter().any(|block| matches!(
            block.as_ref(),
            MarkdownBlock::Footnotes(items) if !items.is_empty()
        )),
        "footnote definition spanning prefix and tail must resolve on finalization"
    );
}

#[test]
fn sealed_preparsed_batch_skips_digest_while_enforcing_range_and_unpaired_safety() {
    use nmd_protocol::chat::AssistantMessageItem;

    use super::{PreparsedHistoryItems, preparse_transcript_markdown};

    let older = vec![TranscriptItem::AssistantMessage(Box::new(
        AssistantMessageItem {
            id: TranscriptItemId::from("a-1"),
            turn: 1,
            text: "aaaa".to_string(),
            images: None,
            async_questions: None,
            streaming: false,
            created_at_ms: 1_000,
        },
    ))];
    let sealed = PreparsedHistoryItems::new(older);
    let (items, mut preparsed) = sealed.into_parts();

    assert!(
        preparsed
            .assistant_blocks
            .get(&TranscriptItemId::from("a-1"))
            .is_some_and(|entry| entry.digest.is_none()),
        "sealed batch must not compute ContentDigest"
    );

    // Index outside trusted range 0..1 must never match a trusted entry without a digest.
    assert!(
        preparsed
            .take_assistant(1, &TranscriptItemId::from("a-1"), "bbbb", false)
            .is_none()
    );

    // Index inside trusted range 0..1 hits in O(1) without hashing.
    assert!(
        preparsed
            .take_assistant(0, &TranscriptItemId::from("a-1"), "aaaa", false)
            .is_some()
    );

    // Unpaired preparsed batch still checks ContentDigest and rejects same-length swaps.
    let mut unpaired = preparse_transcript_markdown(&items);

    assert!(
        unpaired
            .take_assistant(0, &TranscriptItemId::from("a-1"), "bbbb", false)
            .is_none()
    );
    assert!(
        unpaired
            .take_assistant(0, &TranscriptItemId::from("a-1"), "aaaa", false)
            .is_some()
    );
}

#[test]
fn preparsed_async_replies_and_incremental_index_avoid_ui_decode_and_evict_in_ok() {
    use nmd_chat_core::{
        AsyncQuestionReplyEntry, async_question_item_id, format_async_question_reply_message,
    };

    use super::PreparsedHistoryItems;

    let reply_item = |id: &str, msg_id: &str| {
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from(id),
            turn: 1,
            text: format_async_question_reply_message(&[AsyncQuestionReplyEntry {
                question_item_id: async_question_item_id(msg_id, 0),
                question: "Pick?".to_string(),
                answer: "Option A".to_string(),
            }]),
            attachments: Vec::new(),
            references: None,
            created_at_ms: 1_000,
        }))
    };

    let sealed =
        PreparsedHistoryItems::new(vec![reply_item("r-1", "m-1"), reply_item("r-2", "m-2")]);
    let (items, mut preparsed) = sealed.into_parts();
    assert_eq!(preparsed.async_user_replies.len(), 2);

    let versions = vec![10u64, 20u64];
    let mut grouper = TranscriptGrouper::new();

    let _ = grouper.reconcile_with_versions_and_preparsed(
        &items,
        Some(&versions),
        Some(&mut preparsed),
        &[],
        None,
        &[],
        false,
        None,
    );

    assert!(
        preparsed.is_empty(),
        "preparsed async replies must be consumed during reconcile"
    );
    assert!(grouper.answered_async_index.is_message_answered("m-1", 1));
    assert!(grouper.answered_async_index.is_message_answered("m-2", 1));
    assert!(
        grouper
            .async_reply_cache
            .values()
            .all(|entry| entry.text_digest.is_none()),
        "versioned cached async replies must skip ContentDigest hashing"
    );

    // Removing r-2 evicts it from both async_reply_cache and answered_async_index.
    let _ = grouper.reconcile_with_versions_and_preparsed(
        &items[..1],
        Some(&versions[..1]),
        None,
        &[],
        None,
        &[],
        false,
        None,
    );

    assert_eq!(grouper.async_reply_cache.len(), 1);
    assert!(grouper.answered_async_index.is_message_answered("m-1", 1));
    assert!(!grouper.answered_async_index.is_message_answered("m-2", 1));
}

pub(crate) fn user_item(id: &str, turn: u32, text: &str, ts: u64) -> TranscriptItem {
    TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: TranscriptItemId::from(id),
        turn,
        text: text.to_string(),
        attachments: Vec::new(),
        references: None,
        created_at_ms: ts,
    }))
}

pub(crate) fn assistant_item(
    id: &str,
    turn: u32,
    text: &str,
    streaming: bool,
    ts: u64,
) -> TranscriptItem {
    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
        id: TranscriptItemId::from(id),
        turn,
        text: text.to_string(),
        images: None,
        async_questions: None,
        streaming,
        created_at_ms: ts,
    }))
}

fn thought_item(id: &str, turn: u32, text: &str, streaming: bool, ts: u64) -> TranscriptItem {
    TranscriptItem::Thought(Box::new(ThoughtItem {
        id: TranscriptItemId::from(id),
        turn,
        text: text.to_string(),
        streaming,
        created_at_ms: ts,
    }))
}

pub(crate) fn tool_item(
    id: &str,
    turn: u32,
    ty: ToolCallType,
    status: ToolCallStatus,
    title: &str,
    diffs: Option<Vec<ToolDiff>>,
    ts: u64,
) -> TranscriptItem {
    TranscriptItem::ToolCall(Box::new(ToolCallItem {
        id: TranscriptItemId::from(id),
        turn,
        tool_call_id: ToolCallId::from(format!("tc-{id}")),
        name: title.to_string(),
        title: title.to_string(),
        tool_type: ty,
        status,
        locations: vec![ToolLocation {
            path: "src/main.rs".to_string(),
            line: Some(12),
        }],
        diffs,
        images: None,
        html_render: None,
        input_text: None,
        output_text: Some("ok\n".to_string()),
        exit_code: Some(0),
        created_at_ms: ts,
    }))
}

fn turn_status_span(
    id: &str,
    turn: u32,
    status: TurnOutcome,
    started_at_ms: u64,
    ended_at_ms: u64,
) -> TranscriptItem {
    TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
        id: TranscriptItemId::from(id),
        turn,
        status,
        started_at_ms,
        ended_at_ms,
        duration_ms: ended_at_ms.saturating_sub(started_at_ms),
        plan: None,
        created_at_ms: ended_at_ms,
    }))
}

fn turn_status_item(id: &str, turn: u32, status: TurnOutcome, ts: u64) -> TranscriptItem {
    TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
        id: TranscriptItemId::from(id),
        turn,
        status,
        started_at_ms: ts.saturating_sub(1_000),
        ended_at_ms: ts,
        duration_ms: 1_000,
        plan: None,
        created_at_ms: ts,
    }))
}

fn html_tool_item(
    id: &str,
    turn: u32,
    status: ToolCallStatus,
    name: &str,
    html_render: Option<HtmlRenderRef>,
    output_text: Option<String>,
    ts: u64,
) -> TranscriptItem {
    TranscriptItem::ToolCall(Box::new(ToolCallItem {
        id: TranscriptItemId::from(id),
        turn,
        tool_call_id: ToolCallId::from(format!("tc-{id}")),
        name: name.to_string(),
        title: name.to_string(),
        tool_type: ToolCallType::Other,
        status,
        locations: Vec::new(),
        diffs: None,
        images: None,
        html_render,
        input_text: None,
        output_text,
        exit_code: Some(0),
        created_at_ms: ts,
    }))
}

#[test]
fn grouper_preserves_historical_arc_pointers_during_streaming_append() {
    let mut grouper = TranscriptGrouper::new();

    let mut items = vec![
        user_item("u1", 1, "First question", 1000),
        assistant_item("a1", 1, "First answer", false, 1500),
        turn_status_span("ts1", 1, TurnOutcome::Completed, 1000, 2000),
        user_item("u2", 2, "Second question", 3000),
        assistant_item("a2", 2, "Streaming start", true, 3200),
    ];
    grouper.reconcile(&items, &[], true);
    assert_eq!(grouper.len(), 5);
    let before_ptrs: Vec<Rc<PreparedRow>> = grouper.rows().to_vec();

    if let TranscriptItem::AssistantMessage(msg) = &mut items[4] {
        msg.text.push_str(" and more streamed tokens");
    }

    let update = grouper.reconcile(&items, &[], true);
    assert_eq!(update, GrouperUpdate::Remeasure(4..5));

    for (idx, prev_row) in before_ptrs.iter().enumerate().take(4) {
        assert!(
            Rc::ptr_eq(prev_row, &grouper.rows()[idx]),
            "historical row {idx} should retain identical Rc pointer"
        );
    }

    assert!(!Rc::ptr_eq(&before_ptrs[4], &grouper.rows()[4]));
}

#[test]
fn grouper_merges_work_groups_and_aggregates_turn_diffs() {
    let mut grouper = TranscriptGrouper::new();

    let diff = ToolDiff {
        path: "crates/app/src/lib.rs".to_string(),
        old_text: Some("line1\nline2\n".to_string()),
        new_text: "line1\nline2_updated\nline3\n".to_string(),
        change_type: Some(ToolDiffChangeType::Edited),
        truncated: None,
        precomputed: None,
    };
    let stats = compute_tool_diff_summary(&diff);
    assert_eq!(stats.added, 2);
    assert_eq!(stats.deleted, 1);

    let plan = vec![
        PlanStep {
            content: "Inspect files".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        },
        PlanStep {
            content: "Apply patch".to_string(),
            status: PlanStepStatus::InProgress,
            priority: None,
        },
    ];

    let items = vec![
        user_item("u1", 1, "Update lib.rs", 1000),
        thought_item("th1", 1, "Inspecting workspace structure", false, 1100),
        tool_item(
            "t1",
            1,
            ToolCallType::Read,
            ToolCallStatus::Completed,
            "Read src/main.rs",
            None,
            1200,
        ),
        tool_item(
            "t2",
            1,
            ToolCallType::Edit,
            ToolCallStatus::Completed,
            "Edit lib.rs",
            Some(vec![diff]),
            1500,
        ),
        assistant_item("a1", 1, "Updated `lib.rs` cleanly.", false, 2000),
        turn_status_span("ts1", 1, TurnOutcome::Completed, 1000, 2100),
    ];
    grouper.reconcile(&items, &plan, false);
    assert_eq!(grouper.len(), 4);

    match grouper.rows()[1].as_ref() {
        PreparedRow::WorkGroup(work) => {
            assert!(!work.streaming);
            // Completed turns without pending steps settle trailing InProgress steps to Completed.
            assert_eq!(work.plan_completed, 2);
            assert_eq!(work.plan_total, 2);
            assert_eq!(work.plan_steps.len(), 2);
            assert!(
                work.plan_steps
                    .iter()
                    .all(|step| step.status == PlanStepStatus::Completed)
            );
            assert_eq!(work.semantic_groups.len(), 3);
        }
        other => panic!("expected WorkGroup at row 1, got {other:?}"),
    }

    match grouper.rows()[3].as_ref() {
        PreparedRow::TurnFooter(footer) => {
            assert_eq!(footer.diff_files.len(), 1);
            assert_eq!(footer.total_added, 2);
            assert_eq!(footer.total_deleted, 1);
            assert!(footer.has_copy_text);
        }
        other => panic!("expected TurnFooter at row 4, got {other:?}"),
    }
}

#[test]
fn inline_plan_card_shows_only_on_latest_turn_and_focus_line_uses_update_focus() {
    let mut grouper = TranscriptGrouper::new();

    let plan = vec![
        PlanStep {
            content: "Build approval cards".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        },
        PlanStep {
            content: "Add inline task card".to_string(),
            status: PlanStepStatus::InProgress,
            priority: None,
        },
        PlanStep {
            content: "Run verification suite".to_string(),
            status: PlanStepStatus::Pending,
            priority: None,
        },
    ];

    let update_focus_tool = TranscriptItem::ToolCall(Box::new(ToolCallItem {
        id: TranscriptItemId::from("tc-focus"),
        turn: 2,
        tool_call_id: ToolCallId::from("tc-focus"),
        name: "update_focus".to_string(),
        title: "Adding Waiting approval state and bridge APIs".to_string(),
        tool_type: ToolCallType::Other,
        status: ToolCallStatus::Completed,
        locations: Vec::new(),
        diffs: None,
        images: None,
        html_render: None,
        input_text: None,
        output_text: None,
        exit_code: None,
        created_at_ms: 2100,
    }));

    let update_steps_tool = TranscriptItem::ToolCall(Box::new(ToolCallItem {
        id: TranscriptItemId::from("tc-steps"),
        turn: 2,
        tool_call_id: ToolCallId::from("tc-steps"),
        name: "update_steps".to_string(),
        title: "Update steps".to_string(),
        tool_type: ToolCallType::Other,
        status: ToolCallStatus::Completed,
        locations: Vec::new(),
        diffs: None,
        images: None,
        html_render: None,
        input_text: None,
        output_text: None,
        exit_code: None,
        created_at_ms: 2150,
    }));

    let items = vec![
        user_item("u1", 1, "First prompt", 1000),
        assistant_item("a1", 1, "First reply", false, 1200),
        user_item("u2", 2, "Second prompt", 2000),
        update_focus_tool,
        update_steps_tool,
        tool_item(
            "t-read",
            2,
            ToolCallType::Read,
            ToolCallStatus::InProgress,
            "Read chat_view.rs",
            None,
            2200,
        ),
    ];
    grouper.reconcile(&items, &plan, true);

    let plan_cards: Vec<(usize, u32)> = grouper
        .rows()
        .iter()
        .enumerate()
        .filter_map(|(idx, row)| match row.as_ref() {
            PreparedRow::PlanCard(card) => Some((idx, card.turn)),
            _ => None,
        })
        .collect();
    assert_eq!(plan_cards.len(), 1, "only latest turn must render PlanCard");
    assert_eq!(plan_cards[0].1, 2, "PlanCard must belong to latest turn");

    let user2_idx = grouper
        .rows()
        .iter()
        .position(|row| matches!(row.as_ref(), PreparedRow::UserMessage(u) if u.turn == 2))
        .expect("turn 2 user row");

    assert_eq!(
        plan_cards[0].0,
        user2_idx + 1,
        "PlanCard must sit directly below latest user message"
    );

    let work = grouper
        .rows()
        .iter()
        .find_map(|row| match row.as_ref() {
            PreparedRow::WorkGroup(wg) if wg.turn == 2 => Some(wg),
            _ => None,
        })
        .expect("turn 2 work group");

    assert_eq!(
        work.focus_label.as_ref(),
        "Adding Waiting approval state and bridge APIs"
    );
    assert_eq!(
        work.semantic_groups.len(),
        1,
        "update_focus and update_steps must be filtered from semantic tool groups"
    );

    // Without update_focus or running tools, focus_label falls back to the InProgress plan step.
    let fallback_items = vec![
        user_item("u1", 1, "First prompt", 1000),
        assistant_item("a1", 1, "First reply", false, 1200),
        user_item("u2", 2, "Second prompt", 2000),
        tool_item(
            "t-done",
            2,
            ToolCallType::Read,
            ToolCallStatus::Completed,
            "Read lib.rs",
            None,
            2100,
        ),
    ];
    grouper.reconcile(&fallback_items, &plan, true);

    let fallback_work = grouper
        .rows()
        .iter()
        .find_map(|row| match row.as_ref() {
            PreparedRow::WorkGroup(wg) if wg.turn == 2 => Some(wg),
            _ => None,
        })
        .expect("fallback turn 2 work group");
    assert_eq!(fallback_work.focus_label.as_ref(), "Add inline task card");

    // While the turn is still active, all-Completed steps keep the live PlanCard mounted
    // until the turn settles.
    let all_done_plan = vec![
        PlanStep {
            content: "Build approval cards".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        },
        PlanStep {
            content: "Add inline task card".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        },
    ];
    grouper.reconcile(&fallback_items, &all_done_plan, true);

    assert!(
        grouper
            .rows()
            .iter()
            .any(|row| matches!(row.as_ref(), PreparedRow::PlanCard(card) if card.turn == 2)),
        "live PlanCard must remain mounted until the active turn settles"
    );

    // Once the turn settles, the live PlanCard collapses into the turn's final WorkGroup chip.
    let mut settled_items = fallback_items;
    settled_items.push(assistant_item("a2-final", 2, "Done!", false, 2300));

    settled_items.push(TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
        id: TranscriptItemId::from("ts2"),
        turn: 2,
        status: TurnOutcome::Completed,
        started_at_ms: 2000,
        ended_at_ms: 2400,
        duration_ms: 400,
        plan: Some(all_done_plan.clone()),
        created_at_ms: 2400,
    })));

    grouper.reconcile(&settled_items, &all_done_plan, false);

    assert!(
        !grouper
            .rows()
            .iter()
            .any(|row| matches!(row.as_ref(), PreparedRow::PlanCard(_))),
        "live PlanCard must collapse once the turn settles"
    );

    let done_work = grouper
        .rows()
        .iter()
        .find_map(|row| match row.as_ref() {
            PreparedRow::WorkGroup(wg) if wg.turn == 2 => Some(wg),
            _ => None,
        })
        .expect("done turn 2 work group");
    assert_eq!(done_work.plan_total, 2);
    assert_eq!(done_work.plan_completed, 2);
    assert_eq!(done_work.plan_steps.len(), 2);
}

#[test]
fn live_plan_card_advances_above_trailing_work_and_prose_then_collapses_into_last_work_chip() {
    let mut grouper = TranscriptGrouper::new();

    let plan = vec![
        PlanStep {
            content: "Inspect code".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        },
        PlanStep {
            content: "Apply fix".to_string(),
            status: PlanStepStatus::InProgress,
            priority: None,
        },
    ];

    // Stage 1: [User, WorkGroup_1] -> PlanCard sits above active WorkGroup_1.
    let mut items = vec![
        user_item("u1", 1, "Fix issue", 1000),
        tool_item(
            "t1",
            1,
            ToolCallType::Read,
            ToolCallStatus::InProgress,
            "Read a.rs",
            None,
            1100,
        ),
    ];
    grouper.reconcile(&items, &plan, true);

    assert!(matches!(
        grouper.rows()[0].as_ref(),
        PreparedRow::UserMessage(_)
    ));
    assert!(matches!(
        grouper.rows()[1].as_ref(),
        PreparedRow::PlanCard(_)
    ));
    assert!(matches!(
        grouper.rows()[2].as_ref(),
        PreparedRow::WorkGroup(_)
    ));

    // Stage 2: WorkGroup_1 finishes and Assistant_1 streams -> PlanCard moves below WorkGroup_1
    // and stays above Assistant_1.
    if let TranscriptItem::ToolCall(tc) = &mut items[1] {
        tc.status = ToolCallStatus::Completed;
    }

    items.push(assistant_item(
        "a1",
        1,
        "Found the root cause, applying fix next.",
        true,
        1200,
    ));

    grouper.reconcile(&items, &plan, true);

    assert!(matches!(
        grouper.rows()[1].as_ref(),
        PreparedRow::WorkGroup(_)
    ));
    assert!(matches!(
        grouper.rows()[2].as_ref(),
        PreparedRow::PlanCard(_)
    ));
    assert!(matches!(
        grouper.rows()[3].as_ref(),
        PreparedRow::AssistantMarkdown(_)
    ));

    // Stage 3: Assistant_1 finishes and WorkGroup_2 starts -> PlanCard advances below Assistant_1
    // and stays above active WorkGroup_2.
    if let TranscriptItem::AssistantMessage(msg) = &mut items[2] {
        msg.streaming = false;
    }

    items.push(tool_item(
        "t2",
        1,
        ToolCallType::Edit,
        ToolCallStatus::InProgress,
        "Edit a.rs",
        None,
        1300,
    ));

    grouper.reconcile(&items, &plan, true);

    assert!(matches!(
        grouper.rows()[1].as_ref(),
        PreparedRow::WorkGroup(_)
    ));
    assert!(matches!(
        grouper.rows()[2].as_ref(),
        PreparedRow::AssistantMarkdown(_)
    ));
    assert!(matches!(
        grouper.rows()[3].as_ref(),
        PreparedRow::PlanCard(_)
    ));
    assert!(matches!(
        grouper.rows()[4].as_ref(),
        PreparedRow::WorkGroup(_)
    ));

    // Stage 4: WorkGroup_2 finishes and final Assistant_2 streams with all steps Completed ->
    // PlanCard moves between WorkGroup_2 and Assistant_2.
    if let TranscriptItem::ToolCall(tc) = &mut items[3] {
        tc.status = ToolCallStatus::Completed;
    }

    items.push(assistant_item(
        "a2",
        1,
        "Applied the fix and verified.",
        true,
        1400,
    ));

    let done_plan = vec![
        PlanStep {
            content: "Inspect code".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        },
        PlanStep {
            content: "Apply fix".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        },
    ];
    grouper.reconcile(&items, &done_plan, true);

    assert!(matches!(
        grouper.rows()[3].as_ref(),
        PreparedRow::WorkGroup(_)
    ));
    assert!(matches!(
        grouper.rows()[4].as_ref(),
        PreparedRow::PlanCard(_)
    ));
    assert!(matches!(
        grouper.rows()[5].as_ref(),
        PreparedRow::AssistantMarkdown(_)
    ));

    // Stage 5: Turn 1 settles -> live PlanCard collapses into WorkGroup_2 only (not WorkGroup_1).
    if let TranscriptItem::AssistantMessage(msg) = &mut items[4] {
        msg.streaming = false;
    }

    items.push(TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
        id: TranscriptItemId::from("ts1"),
        turn: 1,
        status: TurnOutcome::Completed,
        started_at_ms: 1000,
        ended_at_ms: 1500,
        duration_ms: 500,
        plan: Some(done_plan.clone()),
        created_at_ms: 1500,
    })));

    grouper.reconcile(&items, &done_plan, false);

    assert!(
        !grouper
            .rows()
            .iter()
            .any(|row| matches!(row.as_ref(), PreparedRow::PlanCard(_))),
        "live PlanCard must collapse when Turn 1 settles"
    );

    let work_groups: Vec<&WorkGroupRow> = grouper
        .rows()
        .iter()
        .filter_map(|row| match row.as_ref() {
            PreparedRow::WorkGroup(wg) => Some(wg),
            _ => None,
        })
        .collect();

    assert_eq!(work_groups.len(), 2);
    assert!(
        work_groups[0].plan_steps.is_empty(),
        "earlier WorkGroup must not duplicate the settled plan chip"
    );
    assert_eq!(work_groups[1].plan_steps.len(), 2);
    assert_eq!(work_groups[1].plan_completed, 2);
    assert_eq!(work_groups[1].plan_total, 2);

    // Stage 6: Turn 2 settles with a plan but no WorkGroup -> standalone PlanChip above Assistant_3,
    // while Turn 1 retains its WorkGroup chip.
    let turn2_plan = vec![PlanStep {
        content: "Answer directly".to_string(),
        status: PlanStepStatus::Completed,
        priority: None,
    }];

    items.push(user_item("u2", 2, "Quick question", 2000));
    items.push(assistant_item("a3", 2, "Direct answer.", false, 2100));

    items.push(TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
        id: TranscriptItemId::from("ts2"),
        turn: 2,
        status: TurnOutcome::Completed,
        started_at_ms: 2000,
        ended_at_ms: 2200,
        duration_ms: 200,
        plan: Some(turn2_plan.clone()),
        created_at_ms: 2200,
    })));

    grouper.reconcile(&items, &turn2_plan, false);

    let chip_pos = grouper
        .rows()
        .iter()
        .position(|row| matches!(row.as_ref(), PreparedRow::PlanChip(chip) if chip.turn == 2))
        .expect("standalone PlanChip for settled turn without WorkGroup");

    assert!(matches!(
        grouper.rows()[chip_pos + 1].as_ref(),
        PreparedRow::AssistantMarkdown(msg) if msg.turn == 2
    ));
    assert!(
        grouper.rows().iter().any(|row| {
            matches!(
                row.as_ref(),
                PreparedRow::WorkGroup(wg) if wg.turn == 1 && wg.plan_steps.len() == 2
            )
        }),
        "Turn 1 must retain its settled plan chip after Turn 2 completes"
    );
}

#[test]
fn settled_completed_turn_plan_chip_promotes_trailing_in_progress_step_for_persisted_history() {
    let mut grouper = TranscriptGrouper::new();

    let trailing_in_progress_plan = vec![
        PlanStep {
            content: "Check references".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        },
        PlanStep {
            content: "Fix CI token permissions".to_string(),
            status: PlanStepStatus::InProgress,
            priority: None,
        },
    ];

    let cancelled_plan = vec![
        PlanStep {
            content: "Check references".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        },
        PlanStep {
            content: "Deploy worker".to_string(),
            status: PlanStepStatus::InProgress,
            priority: None,
        },
    ];

    let paused_plan = vec![
        PlanStep {
            content: "Step 1".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        },
        PlanStep {
            content: "Step 2".to_string(),
            status: PlanStepStatus::InProgress,
            priority: None,
        },
        PlanStep {
            content: "Step 3".to_string(),
            status: PlanStepStatus::Pending,
            priority: None,
        },
    ];

    let items = vec![
        // Turn 1: persisted Completed turn with trailing InProgress -> settles to 2/2.
        user_item("u1", 1, "Fix permissions", 1000),
        tool_item(
            "t1",
            1,
            ToolCallType::Execute,
            ToolCallStatus::Completed,
            "Update token",
            None,
            1100,
        ),
        assistant_item("a1", 1, "All done.", false, 1200),
        TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
            id: TranscriptItemId::from("ts1"),
            turn: 1,
            status: TurnOutcome::Completed,
            started_at_ms: 1000,
            ended_at_ms: 1300,
            duration_ms: 300,
            plan: Some(trailing_in_progress_plan),
            created_at_ms: 1300,
        })),
        // Turn 2: persisted Cancelled turn with trailing InProgress -> stays 1/2.
        user_item("u2", 2, "Deploy", 2000),
        tool_item(
            "t2",
            2,
            ToolCallType::Execute,
            ToolCallStatus::Completed,
            "Check",
            None,
            2100,
        ),
        TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
            id: TranscriptItemId::from("ts2"),
            turn: 2,
            status: TurnOutcome::Cancelled,
            started_at_ms: 2000,
            ended_at_ms: 2200,
            duration_ms: 200,
            plan: Some(cancelled_plan),
            created_at_ms: 2200,
        })),
        // Turn 3: persisted Completed turn with remaining Pending step -> stays 1/3.
        user_item("u3", 3, "Multi-step", 3000),
        tool_item(
            "t3",
            3,
            ToolCallType::Read,
            ToolCallStatus::Completed,
            "Read config",
            None,
            3100,
        ),
        assistant_item("a3", 3, "Need input before step 3.", false, 3200),
        TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
            id: TranscriptItemId::from("ts3"),
            turn: 3,
            status: TurnOutcome::Completed,
            started_at_ms: 3000,
            ended_at_ms: 3300,
            duration_ms: 300,
            plan: Some(paused_plan),
            created_at_ms: 3300,
        })),
    ];
    grouper.reconcile(&items, &[], false);

    let wg_for = |turn: u32| -> &WorkGroupRow {
        grouper
            .rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::WorkGroup(wg) if wg.turn == turn => Some(wg),
                _ => None,
            })
            .expect("work group for turn")
    };
    let wg1 = wg_for(1);

    assert_eq!(wg1.plan_completed, 2);
    assert_eq!(wg1.plan_total, 2);
    assert!(
        wg1.plan_steps
            .iter()
            .all(|step| step.status == PlanStepStatus::Completed)
    );

    let wg2 = wg_for(2);
    assert_eq!(wg2.plan_completed, 1);
    assert_eq!(wg2.plan_total, 2);
    assert_eq!(wg2.plan_steps[1].status, PlanStepStatus::InProgress);
    let wg3 = wg_for(3);
    assert_eq!(wg3.plan_completed, 1);
    assert_eq!(wg3.plan_total, 3);
    assert_eq!(wg3.plan_steps[1].status, PlanStepStatus::InProgress);
    assert_eq!(wg3.plan_steps[2].status, PlanStepStatus::Pending);
}

#[test]
fn grouper_places_fork_banner_and_boundary_around_inherited_turns() {
    let parent_id = ChatId::from("parent-chat");

    // 1. Fork point on TurnStatus places ForkBoundary after TurnFooter(1) and before new turns.
    let items_with_status = vec![
        user_item("u1", 1, "Inherited prompt", 1_000),
        assistant_item("a1", 1, "Inherited reply", false, 2_000),
        turn_status_item("s1", 1, TurnOutcome::Completed, 3_000),
        user_item("u2", 2, "Follow-up in fork", 4_000),
        assistant_item("a2", 2, "Fork reply", false, 5_000),
        turn_status_item("s2", 2, TurnOutcome::Completed, 6_000),
    ];

    let fork_info = ForkBannerInfo {
        parent_chat_id: parent_id.clone(),
        parent_title: Some(SharedString::from("Parent Chat")),
        parent_available: true,
        forked_from_turn: Some(1),
        forked_from_item_id: Some(TranscriptItemId::from("s1")),
    };

    let mut grouper = TranscriptGrouper::new();
    grouper.reconcile_with_context(&items_with_status, &[], None, &[], false, Some(&fork_info));
    let rows = grouper.rows();
    assert!(matches!(rows[0].as_ref(), PreparedRow::ForkBanner(_)));

    let footer_1_idx = rows
        .iter()
        .position(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(f) if f.turn == 1))
        .expect("turn 1 footer");
    let boundary_idx = rows
        .iter()
        .position(|row| matches!(row.as_ref(), PreparedRow::ForkBoundary(_)))
        .expect("fork boundary");
    let user_2_idx = rows
        .iter()
        .position(|row| matches!(row.as_ref(), PreparedRow::UserMessage(u) if u.turn == 2))
        .expect("turn 2 user");

    assert_eq!(boundary_idx, footer_1_idx + 1);
    assert_eq!(user_2_idx, boundary_idx + 1);

    // 2. Optimistic pending user message sits below ForkBoundary when fork has only inherited turns.
    let inherited_only = vec![
        user_item("u1", 1, "Inherited prompt", 1_000),
        assistant_item("a1", 1, "Inherited reply", false, 2_000),
    ];

    let pending_user = UserMessageItem {
        id: TranscriptItemId::from("pending-1"),
        turn: 2,
        text: "Optimistic prompt".to_string(),
        attachments: Vec::new(),
        references: None,
        created_at_ms: 4_000,
    };

    let fork_on_assistant = ForkBannerInfo {
        parent_chat_id: parent_id.clone(),
        parent_title: Some(SharedString::from("Parent Chat")),
        parent_available: true,
        forked_from_turn: Some(1),
        forked_from_item_id: Some(TranscriptItemId::from("a1")),
    };

    grouper.reconcile_with_context(
        &inherited_only,
        &[pending_user],
        None,
        &[],
        false,
        Some(&fork_on_assistant),
    );

    let rows = grouper.rows();
    let footer_1_idx = rows
        .iter()
        .position(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(f) if f.turn == 1))
        .expect("turn 1 footer");

    let boundary_idx = rows
        .iter()
        .position(|row| matches!(row.as_ref(), PreparedRow::ForkBoundary(_)))
        .expect("fork boundary");
    let pending_idx = rows
        .iter()
        .position(|row| matches!(row.as_ref(), PreparedRow::UserMessage(u) if u.turn == 2))
        .expect("pending user");

    assert_eq!(boundary_idx, footer_1_idx + 1);
    assert_eq!(pending_idx, boundary_idx + 1);

    // 3. Fork item inside a WorkGroup still places ForkBoundary after that group's turn footer.
    let work_group_items = vec![
        user_item("u1", 1, "Run check", 1_000),
        tool_item(
            "t1",
            1,
            ToolCallType::Execute,
            ToolCallStatus::Completed,
            "cargo test",
            None,
            2_000,
        ),
        user_item("u2", 2, "Next step", 3_000),
    ];

    let fork_on_tool = ForkBannerInfo {
        parent_chat_id: parent_id.clone(),
        parent_title: Some(SharedString::from("Parent Chat")),
        parent_available: true,
        forked_from_turn: Some(1),
        forked_from_item_id: Some(TranscriptItemId::from("t1")),
    };

    grouper.reconcile_with_context(
        &work_group_items,
        &[],
        None,
        &[],
        false,
        Some(&fork_on_tool),
    );

    let rows = grouper.rows();
    let work_idx = rows
        .iter()
        .position(|row| matches!(row.as_ref(), PreparedRow::WorkGroup(w) if w.turn == 1))
        .expect("turn 1 work group");

    let boundary_idx = rows
        .iter()
        .position(|row| matches!(row.as_ref(), PreparedRow::ForkBoundary(_)))
        .expect("fork boundary after work group");
    let user_2_idx = rows
        .iter()
        .position(|row| matches!(row.as_ref(), PreparedRow::UserMessage(u) if u.turn == 2))
        .expect("turn 2 user");

    assert!(boundary_idx > work_idx);
    assert!(boundary_idx < user_2_idx);

    // 4. Missing boundary item omits ForkBoundary while keeping ForkBanner at index 0.
    let fork_unloaded = ForkBannerInfo {
        parent_chat_id: parent_id,
        parent_title: Some(SharedString::from("Parent Chat")),
        parent_available: true,
        forked_from_turn: Some(1),
        forked_from_item_id: Some(TranscriptItemId::from("unloaded-item")),
    };
    grouper.reconcile_with_context(&inherited_only, &[], None, &[], false, Some(&fork_unloaded));

    assert!(matches!(
        grouper.rows()[0].as_ref(),
        PreparedRow::ForkBanner(_)
    ));
    assert!(
        !grouper
            .rows()
            .iter()
            .any(|row| matches!(row.as_ref(), PreparedRow::ForkBoundary(_)))
    );

    // 5. Empty forked chat keeps grouper empty so ChatView renders empty state with top banner.
    grouper.reconcile_with_context(&[], &[], None, &[], false, Some(&fork_unloaded));
    assert!(grouper.is_empty());
}

#[test]
fn work_group_extracts_and_deduplicates_html_renders_from_completed_tools_only() {
    let id_a = HtmlRenderId::from("a".repeat(64));
    let id_b = HtmlRenderId::from("b".repeat(64));
    let id_failed = HtmlRenderId::from("f".repeat(64));

    let completed_explicit = html_tool_item(
        "t1",
        1,
        ToolCallStatus::Completed,
        "html_render",
        Some(HtmlRenderRef {
            render_id: id_a.clone(),
            title: "Revenue Chart".to_string(),
            height: 360,
            byte_length: 2048,
        }),
        None,
        1000,
    );

    let completed_duplicate = html_tool_item(
        "t2",
        1,
        ToolCallStatus::Completed,
        "html_render",
        Some(HtmlRenderRef {
            render_id: id_a.clone(),
            title: "Duplicate".to_string(),
            height: 360,
            byte_length: 2048,
        }),
        None,
        1100,
    );

    let completed_json_fallback = html_tool_item(
        "t3",
        1,
        ToolCallStatus::Completed,
        "mcp__niumadev_ui__html_render",
        None,
        Some(format!(
            r#"{{"htmlRender":{{"renderId":"{}","title":"Fallback Card","height":420,"byteLength":4096}}}}"#,
            id_b.as_str()
        )),
        1200,
    );

    let failed_render = html_tool_item(
        "t4",
        1,
        ToolCallStatus::Failed,
        "html_render",
        Some(HtmlRenderRef {
            render_id: id_failed,
            title: "Should Ignore".to_string(),
            height: 300,
            byte_length: 100,
        }),
        None,
        1300,
    );

    let mut grouper = TranscriptGrouper::new();

    grouper.reconcile(
        &[
            user_item("u1", 1, "Render charts", 900),
            completed_explicit,
            completed_duplicate,
            completed_json_fallback,
            failed_render,
        ],
        &[],
        false,
    );

    let wg = grouper
        .rows()
        .iter()
        .find_map(|row| match row.as_ref() {
            PreparedRow::WorkGroup(wg) => Some(wg),
            _ => None,
        })
        .expect("work group row");

    assert_eq!(wg.html_renders.len(), 2);
    assert_eq!(wg.html_renders[0].render_id, id_a);
    assert_eq!(wg.html_renders[0].title, "Revenue Chart");
    assert_eq!(wg.html_renders[1].render_id, id_b);
    assert_eq!(wg.html_renders[1].title, "Fallback Card");
    assert_eq!(wg.html_renders[1].height, 420);
}
