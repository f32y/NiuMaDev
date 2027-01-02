pub(crate) use nmd_protocol::fixtures::{
    assistant_msg_at as assistant_item, tool_call_at as tool_item, user_msg_at as user_item,
};

use std::slice::from_ref;
use std::sync::Arc;

use gpui::SharedString;
use nmd_base::id::{ChatId, TranscriptItemId};
use nmd_chat_core::build_conversation_outline_entries;
use nmd_protocol::chat::{
    AsyncQuestionAnswer, PlanStep, PlanStepStatus, QuestionAnswerOutcome, ThoughtItem,
    ToolCallStatus, ToolCallType, TranscriptItem, TurnOutcome, UserMessageItem,
};
use nmd_protocol::fixtures::{tool_call_at, turn_status_span as protocol_turn_status_span};

use super::{
    ForkBannerInfo, GrouperUpdate, PreparedRow, PreparsedHistoryItems, PreparsedTranscriptMarkdown,
    TranscriptGrouper, WorkGroupRow, WorkStep,
};

fn done_tool(id: &str, turn: u32, ty: ToolCallType, title: &str, ts: u64) -> TranscriptItem {
    tool_call_at(id, turn, ty, ToolCallStatus::Completed, title, None, ts)
}

fn live_tool(id: &str, turn: u32, ty: ToolCallType, title: &str, ts: u64) -> TranscriptItem {
    tool_call_at(id, turn, ty, ToolCallStatus::InProgress, title, None, ts)
}

fn turn_done(
    id: &str,
    turn: u32,
    start: u64,
    end: u64,
    plan: Option<Vec<PlanStep>>,
) -> TranscriptItem {
    protocol_turn_status_span(id, turn, TurnOutcome::Completed, start, end, plan)
}

fn turn_status_item(id: &str, turn: u32, status: TurnOutcome, ts: u64) -> TranscriptItem {
    protocol_turn_status_span(id, turn, status, ts.saturating_sub(1_000), ts, None)
}

fn make_plan(specs: &[(&str, PlanStepStatus)]) -> Vec<PlanStep> {
    specs
        .iter()
        .map(|(content, status)| PlanStep {
            content: (*content).to_string(),
            status: *status,
            priority: None,
        })
        .collect()
}

fn has_row(grouper: &TranscriptGrouper, pred: impl Fn(&PreparedRow) -> bool) -> bool {
    grouper.rows().iter().any(|row| pred(row.as_ref()))
}

fn fork_info(parent_id: &ChatId, item_id: &str) -> ForkBannerInfo {
    ForkBannerInfo {
        parent_chat_id: parent_id.clone(),
        parent_title: Some(SharedString::from("Parent Chat")),
        parent_available: true,
        forked_from_turn: Some(1),
        forked_from_item_id: Some(TranscriptItemId::from(item_id)),
    }
}

fn row_pos(grouper: &TranscriptGrouper, pred: impl Fn(&PreparedRow) -> bool) -> usize {
    grouper
        .rows()
        .iter()
        .position(|row| pred(row.as_ref()))
        .expect("matching row present")
}

fn reconcile_versioned(
    grouper: &mut TranscriptGrouper,
    items: &[TranscriptItem],
    versions: &[u64],
    preparsed: Option<&mut PreparsedTranscriptMarkdown>,
) {
    let _ = grouper.reconcile_with_versions_and_preparsed(
        items,
        Some(versions),
        preparsed,
        &[],
        None,
        &[],
        false,
        None,
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowKind {
    User,
    PlanCard,
    WorkGroup,
    Assistant,
}

fn assert_row_kinds(grouper: &TranscriptGrouper, expected: &[RowKind]) {
    let actual: Vec<RowKind> = grouper
        .rows()
        .iter()
        .filter_map(|row| match row.as_ref() {
            PreparedRow::UserMessage(_) => Some(RowKind::User),
            PreparedRow::PlanCard(_) => Some(RowKind::PlanCard),
            PreparedRow::WorkGroup(_) => Some(RowKind::WorkGroup),
            PreparedRow::AssistantMarkdown(_) => Some(RowKind::Assistant),
            _ => None,
        })
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn fast_update_streaming_thought_updates_tail_work_group_and_falls_back_on_headline_change() {
    let mut grouper = TranscriptGrouper::new();
    let user = user_item("u-1", 1, "Check it", 1_000);

    let mut thought = ThoughtItem {
        id: TranscriptItemId::from("t-1"),
        turn: 1,
        text: "**Inspecting files**\nLooking at step 1".to_string(),
        text_bytes: None,
        text_omitted: false,
        streaming: true,
        created_at_ms: 1_100,
    };

    let items = vec![user, TranscriptItem::Thought(Box::new(thought.clone()))];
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
fn structured_async_question_replies_render_receipt_and_mark_answered_without_xml() {
    let structured_reply = TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: TranscriptItemId::from("r-struct"),
        turn: 1,
        text: "Pick?\nOption A".to_string(),
        text_bytes: None,
        text_omitted: false,
        attachments: Vec::new(),
        references: None,
        async_question_replies: Some(vec![AsyncQuestionAnswer {
            source_message_id: "m-struct".to_string(),
            question_index: 0,
            question: "Pick?".to_string(),
            answer: "Option A".to_string(),
        }]),
        created_at_ms: 1_000,
    }));

    let sealed = PreparsedHistoryItems::new(vec![structured_reply.clone()]);
    let (items, mut preparsed) = sealed.into_parts();
    assert_eq!(preparsed.async_user_replies.len(), 1);

    let versions = vec![42u64];
    let mut grouper = TranscriptGrouper::new();
    reconcile_versioned(&mut grouper, &items, &versions, Some(&mut preparsed));

    assert!(preparsed.is_empty());
    assert!(
        grouper
            .answered_async_index
            .is_message_answered("m-struct", 1)
    );
    assert_eq!(grouper.len(), 1);

    match grouper.get(0).expect("row").as_ref() {
        PreparedRow::QuestionAnswer(qa) => {
            assert_eq!(qa.outcome, QuestionAnswerOutcome::Answered);
            assert_eq!(qa.entries.len(), 1);
            assert_eq!(qa.entries[0].question, "Pick?");
            assert_eq!(qa.entries[0].answer, "Option A");
        }
        other => panic!("expected QuestionAnswer row, got {other:?}"),
    }

    let outline = build_conversation_outline_entries(&[(0, &structured_reply)]);
    assert_eq!(outline.len(), 1);
    assert_eq!(outline[0].user_preview, "Option A");

    let exported = crate::format_chat_as_markdown(
        &crate::ChatExportMetadata::default(),
        from_ref(&structured_reply),
    );
    assert!(exported.contains("> Pick?\n\nOption A"));
}

#[test]
fn live_plan_card_advances_above_trailing_work_and_prose_then_collapses_into_last_work_chip() {
    use RowKind::{Assistant, PlanCard, User, WorkGroup};

    let mut grouper = TranscriptGrouper::new();
    let plan = make_plan(&[
        ("Inspect code", PlanStepStatus::Completed),
        ("Apply fix", PlanStepStatus::InProgress),
    ]);

    // Stage 1: [User, WorkGroup_1] -> PlanCard sits above active WorkGroup_1.
    let mut items = vec![
        user_item("u1", 1, "Fix issue", 1000),
        live_tool("t1", 1, ToolCallType::Read, "Read a.rs", 1100),
    ];
    grouper.reconcile(&items, &plan, true);
    assert_row_kinds(&grouper, &[User, PlanCard, WorkGroup]);

    // Stage 2: WorkGroup_1 finishes and Assistant_1 streams -> PlanCard moves between them.
    if let TranscriptItem::ToolCall(tc) = &mut items[1] {
        Arc::make_mut(tc).status = ToolCallStatus::Completed;
    }

    items.push(assistant_item(
        "a1",
        1,
        "Found root cause, fixing.",
        true,
        1200,
    ));

    grouper.reconcile(&items, &plan, true);
    assert_row_kinds(&grouper, &[User, WorkGroup, PlanCard, Assistant]);

    // Stage 3: Assistant_1 finishes and WorkGroup_2 starts -> PlanCard advances above WorkGroup_2.
    if let TranscriptItem::AssistantMessage(msg) = &mut items[2] {
        msg.streaming = false;
    }

    items.push(live_tool("t2", 1, ToolCallType::Edit, "Edit a.rs", 1300));
    grouper.reconcile(&items, &plan, true);
    assert_row_kinds(&grouper, &[User, WorkGroup, Assistant, PlanCard, WorkGroup]);

    // Stage 4: WorkGroup_2 finishes and final Assistant_2 streams with all steps Completed.
    if let TranscriptItem::ToolCall(tc) = &mut items[3] {
        Arc::make_mut(tc).status = ToolCallStatus::Completed;
    }

    items.push(assistant_item(
        "a2",
        1,
        "Applied fix and verified.",
        true,
        1400,
    ));

    let done_plan = make_plan(&[
        ("Inspect code", PlanStepStatus::Completed),
        ("Apply fix", PlanStepStatus::Completed),
    ]);
    grouper.reconcile(&items, &done_plan, true);
    assert_row_kinds(
        &grouper,
        &[User, WorkGroup, Assistant, WorkGroup, PlanCard, Assistant],
    );

    // Stage 5: Turn 1 settles -> live PlanCard collapses into WorkGroup_2 only (not WorkGroup_1).
    if let TranscriptItem::AssistantMessage(msg) = &mut items[4] {
        msg.streaming = false;
    }

    items.push(turn_done("ts1", 1, 1000, 1500, Some(done_plan.clone())));
    grouper.reconcile(&items, &done_plan, false);
    assert!(
        !has_row(&grouper, |r| matches!(r, PreparedRow::PlanCard(_))),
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
    assert_eq!(
        (
            work_groups[1].plan_steps.len(),
            work_groups[1].plan_completed,
            work_groups[1].plan_total
        ),
        (2, 2, 2)
    );

    // Stage 6: Turn 2 settles with a plan but no WorkGroup -> standalone PlanChip above Assistant_3.
    let turn2_plan = make_plan(&[("Answer directly", PlanStepStatus::Completed)]);
    items.push(user_item("u2", 2, "Quick question", 2000));
    items.push(assistant_item("a3", 2, "Direct answer.", false, 2100));
    items.push(turn_done("ts2", 2, 2000, 2200, Some(turn2_plan.clone())));
    grouper.reconcile(&items, &turn2_plan, false);

    let chip_pos = row_pos(
        &grouper,
        |r| matches!(r, PreparedRow::PlanChip(c) if c.turn == 2),
    );
    assert!(
        matches!(grouper.rows()[chip_pos + 1].as_ref(), PreparedRow::AssistantMarkdown(m) if m.turn == 2)
    );
    assert!(
        has_row(
            &grouper,
            |r| matches!(r, PreparedRow::WorkGroup(wg) if wg.turn == 1 && wg.plan_steps.len() == 2)
        ),
        "Turn 1 must retain its settled plan chip after Turn 2 completes"
    );
}

#[test]
fn grouper_places_fork_banner_and_boundary_around_inherited_turns() {
    let parent_id = ChatId::from("parent-chat");
    let mut grouper = TranscriptGrouper::new();

    let assert_boundary_after_footer = |g: &TranscriptGrouper| {
        let footer = row_pos(
            g,
            |r| matches!(r, PreparedRow::TurnFooter(f) if f.turn == 1),
        );
        let boundary = row_pos(g, |r| matches!(r, PreparedRow::ForkBoundary(_)));
        let user2 = row_pos(
            g,
            |r| matches!(r, PreparedRow::UserMessage(u) if u.turn == 2),
        );
        assert_eq!(boundary, footer + 1);
        assert_eq!(user2, boundary + 1);
    };

    // 1. Fork point on TurnStatus places ForkBoundary after TurnFooter(1) and before new turns.
    let items_with_status = vec![
        user_item("u1", 1, "Inherited prompt", 1_000),
        assistant_item("a1", 1, "Inherited reply", false, 2_000),
        turn_status_item("s1", 1, TurnOutcome::Completed, 3_000),
        user_item("u2", 2, "Follow-up in fork", 4_000),
        assistant_item("a2", 2, "Fork reply", false, 5_000),
        turn_status_item("s2", 2, TurnOutcome::Completed, 6_000),
    ];

    let info_s1 = fork_info(&parent_id, "s1");
    grouper.reconcile_with_context(&items_with_status, &[], None, &[], false, Some(&info_s1));
    assert!(matches!(
        grouper.rows()[0].as_ref(),
        PreparedRow::ForkBanner(_)
    ));
    assert_boundary_after_footer(&grouper);

    // 2. Optimistic pending user message sits below ForkBoundary when fork has only inherited turns.
    let inherited_only = vec![
        user_item("u1", 1, "Inherited prompt", 1_000),
        assistant_item("a1", 1, "Inherited reply", false, 2_000),
    ];

    let pending_user = UserMessageItem {
        id: TranscriptItemId::from("pending-1"),
        turn: 2,
        text: "Optimistic prompt".to_string(),
        text_bytes: None,
        text_omitted: false,
        attachments: Vec::new(),
        references: None,
        async_question_replies: None,
        created_at_ms: 4_000,
    };

    let info_a1 = fork_info(&parent_id, "a1");

    grouper.reconcile_with_context(
        &inherited_only,
        &[pending_user],
        None,
        &[],
        false,
        Some(&info_a1),
    );

    assert_boundary_after_footer(&grouper);

    // 3. Fork item inside a WorkGroup still places ForkBoundary after that group's turn footer.
    let work_group_items = vec![
        user_item("u1", 1, "Run check", 1_000),
        done_tool("t1", 1, ToolCallType::Execute, "cargo test", 2_000),
        user_item("u2", 2, "Next step", 3_000),
    ];

    let info_t1 = fork_info(&parent_id, "t1");
    grouper.reconcile_with_context(&work_group_items, &[], None, &[], false, Some(&info_t1));
    let work_idx = row_pos(
        &grouper,
        |r| matches!(r, PreparedRow::WorkGroup(w) if w.turn == 1),
    );
    let boundary_idx = row_pos(&grouper, |r| matches!(r, PreparedRow::ForkBoundary(_)));
    let user_2_idx = row_pos(
        &grouper,
        |r| matches!(r, PreparedRow::UserMessage(u) if u.turn == 2),
    );
    assert!(boundary_idx > work_idx && boundary_idx < user_2_idx);

    // 4. Missing boundary item omits ForkBoundary while keeping ForkBanner at index 0.
    let info_unloaded = fork_info(&parent_id, "unloaded-item");
    grouper.reconcile_with_context(&inherited_only, &[], None, &[], false, Some(&info_unloaded));
    assert!(matches!(
        grouper.rows()[0].as_ref(),
        PreparedRow::ForkBanner(_)
    ));
    assert!(!has_row(&grouper, |r| matches!(
        r,
        PreparedRow::ForkBoundary(_)
    )));

    // 5. Empty forked chat keeps grouper empty so ChatView renders empty state with top banner.
    grouper.reconcile_with_context(&[], &[], None, &[], false, Some(&info_unloaded));
    assert!(grouper.is_empty());
}

#[test]
fn subagent_groups_bridge_invisible_gaps_and_legacy_spawn_tools_without_empty_work_groups() {
    use nmd_base::id::{SubagentId, ToolCallId};
    use nmd_protocol::chat::{SubagentItem, SubagentStatus, SubagentSummary, ToolCallItem};

    let make_subagent = |id: &str, turn: u32, parent: Option<&str>, ts: u64| {
        TranscriptItem::Subagent(Box::new(SubagentItem {
            id: TranscriptItemId::from(format!("sub-{id}")),
            summary: SubagentSummary {
                subagent_id: SubagentId::from(id),
                parent_subagent_id: parent.map(SubagentId::from),
                turn,
                label: format!("Auditor {id}"),
                agent_type: Some("research".to_string()),
                model: None,
                effort: None,
                status: SubagentStatus::Running,
                started_at_ms: ts,
                settled_at_ms: None,
                tokens: None,
                tool_count: None,
                current_operation: None,
                last_message: None,
                error: None,
                is_background: true,
                can_stop: false,
                has_transcript: true,
            },
            created_at_ms: ts,
        }))
    };

    let make_spawn_tool = |id: &str, turn: u32, name: &str, status: ToolCallStatus, ts: u64| {
        TranscriptItem::ToolCall(Arc::new(ToolCallItem {
            id: TranscriptItemId::from(id),
            turn,
            tool_call_id: ToolCallId::from(id),
            title: name.to_string(),
            name: name.to_string(),
            tool_type: ToolCallType::Other,
            status,
            locations: Vec::new(),
            diffs: None,
            images: None,
            html_render: None,
            input_text: None,
            input_bytes: None,
            input_omitted: false,
            output_text: None,
            output_bytes: None,
            output_omitted: false,
            exit_code: None,
            input_summary: None,
            local_image_paths: None,
            mcp_target: None,
            is_internal_progress: false,
            focus_label: None,
            created_at_ms: ts,
        }))
    };

    // 1. Legacy interleaved `invoke_subagent`, empty thoughts, empty assistant messages, and
    //    `update_focus` collapse cleanly into one SubagentGroup with zero empty WorkGroups.
    let items = vec![
        user_item("u1", 1, "Audit all tests", 1_000),
        make_spawn_tool(
            "t-spawn-1",
            1,
            "invoke_subagent",
            ToolCallStatus::Completed,
            1_100,
        ),
        make_subagent("a", 1, None, 1_200),
        make_spawn_tool(
            "t-spawn-2",
            1,
            "default_api:invoke_subagent",
            ToolCallStatus::Completed,
            1_300,
        ),
        make_subagent("b", 1, None, 1_400),
        TranscriptItem::Thought(Box::new(ThoughtItem {
            id: TranscriptItemId::from("th-empty"),
            turn: 1,
            text: "   ".to_string(),
            text_bytes: None,
            text_omitted: false,
            streaming: false,
            created_at_ms: 1_500,
        })),
        assistant_item("a-empty", 1, "", false, 1_600),
        make_spawn_tool(
            "t-focus",
            1,
            "update_focus",
            ToolCallStatus::Completed,
            1_700,
        ),
        make_subagent("c", 1, None, 1_800),
        assistant_item("a-final", 1, "Started 3 auditors.", false, 1_900),
        turn_status_item("ts-1", 1, TurnOutcome::Completed, 2_000),
    ];

    let mut grouper = TranscriptGrouper::new();
    grouper.reconcile(&items, &[], false);

    assert!(
        !has_row(&grouper, |r| matches!(r, PreparedRow::WorkGroup(_))),
        "suppressed legacy spawn calls and empty thoughts must not emit empty WorkGroup rows"
    );

    let groups: Vec<&[super::SubagentEntry]> = grouper
        .rows()
        .iter()
        .filter_map(|row| match row.as_ref() {
            PreparedRow::SubagentGroup(grp) => Some(grp.entries.as_slice()),
            _ => None,
        })
        .collect();

    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].len(), 3);
    assert_eq!(groups[0][0].summary.subagent_id.as_str(), "a");
    assert_eq!(groups[0][1].summary.subagent_id.as_str(), "b");
    assert_eq!(groups[0][2].summary.subagent_id.as_str(), "c");

    // 2. Real visible tools, failed spawn tools, or different parents still split groups.
    let split_items = vec![
        user_item("u1", 1, "Audit with tool in between", 1_000),
        make_subagent("a", 1, None, 1_100),
        done_tool("t-read", 1, ToolCallType::Read, "Read README.md", 1_200),
        make_subagent("b", 1, None, 1_300),
        make_spawn_tool(
            "t-fail",
            1,
            "invoke_subagent",
            ToolCallStatus::Failed,
            1_400,
        ),
        make_subagent("c", 1, None, 1_500),
        make_subagent("d", 1, Some("parent-x"), 1_600),
    ];

    let mut split_grouper = TranscriptGrouper::new();
    split_grouper.reconcile(&split_items, &[], false);

    let split_groups: Vec<usize> = split_grouper
        .rows()
        .iter()
        .filter_map(|row| match row.as_ref() {
            PreparedRow::SubagentGroup(grp) => Some(grp.entries.len()),
            _ => None,
        })
        .collect();
    assert_eq!(split_groups, vec![1, 1, 1, 1]);
    assert_eq!(
        split_grouper
            .rows()
            .iter()
            .filter(|r| matches!(r.as_ref(), PreparedRow::WorkGroup(_)))
            .count(),
        2
    );
}

#[test]
fn failed_read_tool_with_output_uses_expandable_generic_step() {
    use nmd_base::id::ToolCallId;
    use nmd_protocol::chat::{ToolCallItem, ToolLocation};

    use crate::grouper::WorkStep;

    let make_read = |id: &str, status: ToolCallStatus, output: Option<&str>| {
        TranscriptItem::ToolCall(Arc::new(ToolCallItem {
            id: TranscriptItemId::from(id),
            turn: 1,
            tool_call_id: ToolCallId::from(id),
            title: "Read src/lib.rs".to_string(),
            name: "read_file".to_string(),
            tool_type: ToolCallType::Read,
            status,
            locations: vec![ToolLocation {
                path: "src/lib.rs".to_string(),
                line: None,
            }],
            diffs: None,
            images: None,
            html_render: None,
            input_text: None,
            input_bytes: None,
            input_omitted: false,
            output_text: output.map(Arc::from),
            output_bytes: None,
            output_omitted: false,
            exit_code: None,
            input_summary: None,
            local_image_paths: None,
            mcp_target: None,
            is_internal_progress: false,
            focus_label: None,
            created_at_ms: 1_000,
        }))
    };

    let fail_output = "permission denied reading /protected/secret/file.rs";

    let items = vec![
        user_item("u1", 1, "Read files", 900),
        make_read("t-ok", ToolCallStatus::Completed, Some("fn main() {}")),
        make_read("t-fail", ToolCallStatus::Failed, Some(fail_output)),
    ];

    let fail_output_ptr = match &items[2] {
        TranscriptItem::ToolCall(tc) => tc.output_text.as_deref().expect("fail output").as_ptr(),
        other => panic!("expected tool call, got {other:?}"),
    };

    let mut grouper = TranscriptGrouper::new();
    grouper.reconcile(&items, &[], false);

    let steps: Vec<&WorkStep> = grouper
        .rows()
        .iter()
        .filter_map(|row| match row.as_ref() {
            PreparedRow::WorkGroup(group) => {
                Some(group.semantic_groups.iter().flat_map(|sg| sg.steps.iter()))
            }
            _ => None,
        })
        .flatten()
        .collect();

    assert_eq!(steps.len(), 2);
    assert!(matches!(steps[0], WorkStep::Read { .. }));
    assert!(matches!(
        steps[1],
        WorkStep::GenericTool {
            ty: ToolCallType::Read,
            status: ToolCallStatus::Failed,
            output: Some(out),
            ..
        } if out.as_ref() == fail_output && out.as_ptr() == fail_output_ptr
    ));
}
