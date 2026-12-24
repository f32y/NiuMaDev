use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    Entity, Modifiers, ScrollDelta, ScrollEvent, ScrollSource, SharedString, TestAppContext,
    TouchPhase, VisualTestContext, WindowAppearance, point, px,
};
use nmd_base::id::{ChatId, HtmlRenderId, ToolCallId, TranscriptItemId};
use nmd_chat_ui::{
    ChatView, ChatViewEvent, DIFF_CACHE_CAPACITY, DiffLineType, ForkBannerInfo, GrouperUpdate,
    INITIAL_VISIBLE_DIFF_LINES, MAX_HIGHLIGHT_BLOCK_BYTES, MAX_HIGHLIGHT_CACHE_BYTES,
    MAX_HIGHLIGHT_CACHE_ENTRIES, MAX_HIGHLIGHT_LINE_BYTES, MarkdownBlock, MessageActionTarget,
    PreparedRow, TranscriptGrouper, WorkGroupRow, WorkStep, active_html_webview_count,
    clear_diff_cache, clear_diff_shaped_line_cache, clear_highlight_cache,
    compute_tool_diff_summary, configure_html_webview_host, diff_cache_stats,
    diff_shaped_line_cache_len, format_exact_timestamp, highlight_cache_stats,
    highlight_code_blocking, is_highlight_engine_loaded, is_html_webview_runtime_alive,
    parse_markdown_blocks, peek_or_queue_code_highlight, release_chat_html_previews,
    resolve_syntax_theme,
};
use nmd_i18n::ResolvedLocale;
use nmd_protocol::chat::{
    AssistantMessageItem, ChatPatch, ChatPhase, ChatSnapshot, ChatTurnMetrics, HtmlRenderRef,
    NoticeItem, NoticeLevel, NoticeType, PlanStep, PlanStepStatus, QuestionAnswerItem,
    QuestionAnswerOutcome, QuestionAnswerReceiptEntry, QuestionAnswerRequestType, QuestionPrompt,
    QuestionPromptDeliveryMode, QuestionPromptSource, ThoughtItem, ToolCallItem, ToolCallStatus,
    ToolCallType, ToolDiff, ToolDiffChangeType, ToolLocation, TranscriptItem, TurnOutcome,
    TurnStatusItem, UrlPrompt, UserMessageItem, ViewCursor, ViewOp, ViewSlotPatch, ViewSlots,
    derive_view_slots_activity,
};
use nmd_protocol::state::ChatWidthPreference;
use nmd_ui::{CollapsibleMotion, Theme};
use parking_lot::Mutex;

fn user_item(id: &str, turn: u32, text: &str, ts: u64) -> TranscriptItem {
    TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: TranscriptItemId::from(id),
        turn,
        text: text.to_string(),
        attachments: Vec::new(),
        references: None,
        created_at_ms: ts,
    }))
}

fn assistant_item(id: &str, turn: u32, text: &str, streaming: bool, ts: u64) -> TranscriptItem {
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

fn tool_item(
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

fn init_chat_ui_test(cx: &mut TestAppContext) {
    cx.update(|cx| {
        nmd_ui::init(cx, WindowAppearance::Light);
        nmd_i18n::UiLocale::init(cx, ResolvedLocale::En);
    });
}

fn mount_chat_view<'a>(
    cx: &'a mut TestAppContext,
    chat_id_str: &str,
    workspace_name: &str,
) -> (ChatId, Entity<ChatView>, &'a mut VisualTestContext) {
    init_chat_ui_test(cx);

    let chat_id = ChatId::from(chat_id_str);
    let cid = chat_id.clone();
    let ws = workspace_name.to_string();

    let (pane, visual_cx) = cx.add_window_view(move |_window, cx| {
        ChatView::new(cid, ws, ChatWidthPreference::Comfortable, cx)
    });

    (chat_id, pane, visual_cx)
}

fn click_debug(visual_cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = visual_cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("expected debug selector `{selector}` to be rendered"));

    visual_cx.simulate_click(bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
}

#[test]
fn streaming_markdown_handles_unclosed_code_fences_and_inline_markers() {
    let blocks = parse_markdown_blocks(
        "Here is a **partial bold\n\n```rust\nfn main() {\n    println!(\"hi\");",
        true,
    );

    assert_eq!(blocks.len(), 2);

    assert!(matches!(blocks[0], MarkdownBlock::Paragraph(_)));

    match &blocks[1] {
        MarkdownBlock::CodeBlock {
            language,
            code,
            line_count,
            is_closed,
            ..
        } => {
            assert_eq!(language.as_deref(), Some("rust"));
            assert!(!*is_closed);
            assert_eq!(*line_count, 2);
            assert!(code.contains("fn main()"));
        }
        other => panic!("expected unclosed code block, got {other:?}"),
    }

    let closed_blocks = parse_markdown_blocks("```rust\nfn ok() {}\n```\n", false);

    assert_eq!(closed_blocks.len(), 1);

    match &closed_blocks[0] {
        MarkdownBlock::CodeBlock { is_closed, .. } => assert!(*is_closed),
        other => panic!("expected closed code block, got {other:?}"),
    }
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

#[gpui::test]
async fn chat_view_applies_streaming_patches_and_history_prepends(cx: &mut TestAppContext) {
    let (chat_id, pane, visual_cx) = mount_chat_view(cx, "chat-stream-1", "NiuMaDev");

    let metrics_events = Arc::new(Mutex::new(Vec::new()));
    let metrics_sink = Arc::clone(&metrics_events);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event, _cx| {
            if let ChatViewEvent::MetricsChanged { metrics, .. } = event {
                metrics_sink.lock().push(metrics.clone());
            }
        })
        .detach();
    });

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 2,
                    end_index: 4,
                    total_items: 4,
                },
                items: vec![
                    user_item("u2", 2, "Hello", 5000),
                    assistant_item("a2", 2, "Hi", true, 5100),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Prompting,
                    title: "Stream".to_string(),
                    active_turn_started_at_ms: Some(5000),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let summary = pane.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 1,
                to_revision: 2,
                ops: vec![ViewOp::AppendText {
                    item_id: TranscriptItemId::from("a2"),
                    delta: " there!".to_string(),
                }],
            }],
            cx,
        )
    });

    assert!(summary.items_changed);
    assert!(!summary.phase_changed);
    assert!(!summary.composer_slots_changed);

    // Prepend an older history page and verify total rows increase while cursor start drops to 0.
    pane.update(visual_cx, |pane, cx| {
        pane.prepend_history_page(
            vec![
                user_item("u1", 1, "Earlier prompt", 1000),
                assistant_item("a1", 1, "Earlier reply", false, 1500),
            ],
            0,
            4,
            cx,
        );
    });

    visual_cx.run_until_parked();

    pane.read_with(visual_cx, |pane, _| {
        assert!(!pane.has_more_history());
        assert_eq!(pane.cursor().start_index, 0);
        assert!(pane.row_count() >= 4);
    });

    // Finish turn with backend turn metrics and verify MetricsChanged fires once.
    let settled_metrics = ChatTurnMetrics {
        turn: 2,
        ttft_ms: Some(120),
        api_ttft_ms: None,
        cache_hit_rate: None,
        cached_read_tokens: None,
        cache_write_tokens: None,
        total_input_tokens: Some(40),
        output_tokens: Some(12),
        generation_ms: Some(300),
        tokens_per_sec: Some(40.0),
        tokens_per_sec_estimated: false,
        streaming: false,
        updated_at_ms: 5400,
    };

    pane.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 2,
                to_revision: 3,
                ops: vec![
                    ViewOp::SetStreaming {
                        item_id: TranscriptItemId::from("a2"),
                        streaming: false,
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::TurnMetrics(Some(settled_metrics.clone())),
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Phase(ChatPhase::Ready),
                    },
                ],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    let emitted = metrics_events.lock();

    assert_eq!(emitted.len(), 1);
    assert_eq!(emitted[0].as_ref(), Some(&settled_metrics));
}

#[gpui::test]
async fn chat_view_wheel_scroll_handler_does_not_reborrow_list_state(cx: &mut TestAppContext) {
    let (chat_id, pane, visual_cx) = mount_chat_view(cx, "chat-scroll-reborrow", "NiuMaDev");

    let mut items = Vec::new();

    for turn in 1..=25u32 {
        items.push(user_item(
            &format!("u-{turn}"),
            turn,
            "Scrollable user turn prompt",
            u64::from(turn) * 1000,
        ));

        items.push(assistant_item(
            &format!("a-{turn}"),
            turn,
            "Scrollable assistant reply paragraph with enough vertical height to overflow viewport.",
            false,
            u64::from(turn) * 1000 + 500,
        ));
    }

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 20,
                    end_index: 20 + items.len(),
                    total_items: 20 + items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Scroll".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    visual_cx.simulate_event(ScrollEvent {
        position: point(px(200.0), px(200.0)),
        delta: ScrollDelta::Pixels(point(px(0.0), px(120.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();

    assert!(pane.read_with(visual_cx, |pane, _| pane.show_scroll_to_bottom()));
}

#[gpui::test]
fn chat_status_ignores_async_questions_but_keeps_rpc_waits(cx: &mut TestAppContext) {
    let (chat_id, pane, visual) = mount_chat_view(cx, "chat-questions", "NiuMaDev");

    let asynchronous = QuestionPrompt {
        question_request_id: "async".into(),
        source: QuestionPromptSource::AsyncMessage,
        delivery_mode: QuestionPromptDeliveryMode::Async,
        source_message_id: Some("message".into()),
        tool_call_id: None,
        message: None,
        questions: Vec::new(),
        subagent_id: None,
        subagent_label: None,
    };

    let optional = QuestionPrompt {
        question_request_id: "rpc".into(),
        source: QuestionPromptSource::ElicitationForm,
        delivery_mode: QuestionPromptDeliveryMode::Optional,
        source_message_id: None,
        ..asynchronous.clone()
    };

    let url = UrlPrompt {
        elicitation_request_id: "url".into(),
        elicitation_id: "login".into(),
        tool_call_id: None,
        message: "Log in".into(),
        url: "https://example.invalid".into(),
        display_host: "example.invalid".into(),
        subagent_id: None,
        subagent_label: None,
    };

    pane.update(visual, |pane, cx| {
        let mut slots = ViewSlots {
            phase: ChatPhase::Prompting,
            pending_questions: Some(vec![asynchronous]),
            ..ViewSlots::default()
        };

        let mut check = |slots: &ViewSlots, waiting: bool, question: Option<&str>| {
            pane.apply_snapshot(
                ChatSnapshot {
                    chat_id: chat_id.clone(),
                    cursor: ViewCursor::default(),
                    items: Vec::new(),
                    slots: slots.clone(),
                },
                cx,
            );

            let PreparedRow::PendingStatus(status) = pane.rows().last().unwrap().as_ref() else {
                panic!("missing active turn status");
            };

            assert_eq!(status.waiting_input, waiting);
            assert_eq!(status.waiting_approval, waiting);
            assert_eq!(
                derive_view_slots_activity(slots).has_pending_question,
                question.is_some()
            );
            assert_eq!(
                slots
                    .first_blocking_question()
                    .map(|q| q.question_request_id.as_str()),
                question
            );
        };

        check(&slots, false, None);

        slots.pending_url_elicitations = Some(vec![url]);

        check(&slots, true, None);

        slots.pending_url_elicitations = None;

        slots.pending_questions.as_mut().unwrap().push(optional);

        check(&slots, true, Some("rpc"));
    });
}

#[gpui::test]
async fn chat_view_optimistic_user_message_reconciles_without_duplicates(cx: &mut TestAppContext) {
    let (chat_id, pane, visual_cx) = mount_chat_view(cx, "chat-optimistic", "NiuMaDev");

    // Frame 0: optimistic bubble + starting shimmer appear immediately before runtime responds.
    let pending_id = pane.update(visual_cx, |pane, cx| {
        pane.push_optimistic_user_message(
            "Hello immediately".to_string(),
            Some("Starting Claude...".into()),
            cx,
        )
    });

    visual_cx.run_until_parked();

    pane.read_with(visual_cx, |pane, _| {
        assert_eq!(pane.row_count(), 2);
        assert!(matches!(
            pane.rows()[0].as_ref(),
            PreparedRow::UserMessage(_)
        ));
        assert!(matches!(
            pane.rows()[1].as_ref(),
            PreparedRow::PendingStatus(_)
        ));
    });

    // Intermediate Ready slot from attach_client does not drop the pending status while waiting.
    pane.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 0,
                to_revision: 1,
                ops: vec![ViewOp::ReplaceSlot {
                    slot: ViewSlotPatch::Phase(ChatPhase::Ready),
                }],
            }],
            cx,
        );
    });

    pane.read_with(visual_cx, |pane, _| {
        assert_eq!(pane.row_count(), 2);
    });

    // Real UserMessage arrives and replaces the optimistic bubble with zero duplicates.
    pane.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 1,
                to_revision: 2,
                ops: vec![
                    ViewOp::SpliceItems {
                        from_index: 0,
                        delete_count: 0,
                        items: vec![user_item("real-u1", 1, "Hello immediately", 1000)],
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Phase(ChatPhase::Prompting),
                    },
                ],
            }],
            cx,
        );
    });

    pane.read_with(visual_cx, |pane, _| {
        let user_rows = pane
            .rows()
            .iter()
            .filter(|row| matches!(row.as_ref(), PreparedRow::UserMessage(_)))
            .count();

        assert_eq!(
            user_rows, 1,
            "optimistic and real user bubbles must deduplicate"
        );
        assert!(matches!(
            pane.rows()[1].as_ref(),
            PreparedRow::PendingStatus(_)
        ));
    });

    // Finish turn 1 before verifying rollback on a failed turn 2 prompt.
    pane.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 2,
                to_revision: 3,
                ops: vec![ViewOp::ReplaceSlot {
                    slot: ViewSlotPatch::Phase(ChatPhase::Ready),
                }],
            }],
            cx,
        );
    });

    // Rollback on another failed prompt removes it cleanly.
    let failed_id = pane.update(visual_cx, |pane, cx| {
        pane.push_optimistic_user_message("Will fail".to_string(), None, cx)
    });

    assert_ne!(pending_id, failed_id);

    pane.update(visual_cx, |pane, cx| {
        pane.rollback_optimistic_user_message(&failed_id, cx);
    });

    pane.read_with(visual_cx, |pane, _| {
        assert_eq!(pane.row_count(), 1);
    });
}

#[test]
fn exact_timestamp_formats_same_day_same_year_and_prior_year() {
    assert_eq!(format_exact_timestamp(0, 1_700_000_000_000), None);

    // Mid-year anchor avoids timezone date-boundary edge cases across UTC-12..UTC+14.
    let now_ms: u64 = 1_750_000_000_000;

    let same_day = format_exact_timestamp(now_ms, now_ms).expect("same-day timestamp");

    assert_eq!(same_day.len(), 5, "expected HH:MM, got {same_day}");
    assert_eq!(same_day.matches(':').count(), 1);
    assert!(!same_day.contains('-'));

    // 10 days earlier in June -> guaranteed same local year and different local date everywhere.
    let earlier_same_year_ms = now_ms - 10 * 86_400 * 1000;

    let same_year =
        format_exact_timestamp(earlier_same_year_ms, now_ms).expect("same-year timestamp");

    assert_eq!(same_year.len(), 11, "expected MM-DD HH:MM, got {same_year}");
    assert_eq!(same_year.matches('-').count(), 1);
    assert_eq!(same_year.matches(':').count(), 1);

    // 400 days earlier -> guaranteed previous local year everywhere.
    let prior_year_ms = now_ms - 400 * 86_400 * 1000;
    let prior_year = format_exact_timestamp(prior_year_ms, now_ms).expect("prior-year timestamp");

    assert_eq!(
        prior_year.len(),
        16,
        "expected YYYY-MM-DD HH:MM, got {prior_year}"
    );
    assert_eq!(prior_year.matches('-').count(), 2);
    assert_eq!(prior_year.matches(':').count(), 1);
}

#[gpui::test]
async fn chat_view_exclusively_fades_hovered_historical_and_latest_actions(
    cx: &mut TestAppContext,
) {
    let (chat_id, pane, visual_cx) = mount_chat_view(cx, "chat-hover-actions", "NiuMaDev");

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 6,
                    total_items: 6,
                },
                items: vec![
                    user_item("u1", 1, "First question", 1_750_000_000_000),
                    assistant_item("a1", 1, "First answer", false, 1_750_000_001_000),
                    turn_status_span(
                        "ts1",
                        1,
                        TurnOutcome::Completed,
                        1_750_000_000_000,
                        1_750_000_002_000,
                    ),
                    user_item("u2", 2, "Second question", 1_750_000_010_000),
                    assistant_item("a2", 2, "Second answer", false, 1_750_000_011_000),
                    turn_status_span(
                        "ts2",
                        2,
                        TurnOutcome::Completed,
                        1_750_000_010_000,
                        1_750_000_012_000,
                    ),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Hover".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    // Idle state: only the latest message (turn 2 footer) shows its quick-action bar.
    pane.read_with(visual_cx, |pane, _| {
        assert_eq!(pane.row_count(), 6);
        assert_eq!(pane.latest_action_row_index(), Some(5));
        assert_eq!(
            pane.active_action_target(),
            Some(MessageActionTarget::AgentTurn(2))
        );
    });

    assert!(
        visual_cx
            .debug_bounds("turn-actions:turn-footer-2")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("turn-actions:turn-footer-1")
            .is_none()
    );
    assert!(visual_cx.debug_bounds("user-actions:user-u1").is_none());

    // Hovering the latest turn triggers zero extra redraws since it already owns the action bar.
    let renders_before_latest_hover = pane.read_with(visual_cx, |pane, _| pane.render_count());

    pane.update(visual_cx, |pane, cx| {
        pane.set_message_row_hover(
            "assistant-a2".into(),
            MessageActionTarget::AgentTurn(2),
            true,
            cx,
        );
    });

    visual_cx.run_until_parked();

    pane.read_with(visual_cx, |pane, _| {
        assert_eq!(
            pane.active_action_target(),
            Some(MessageActionTarget::AgentTurn(2))
        );
        assert_eq!(pane.render_count(), renders_before_latest_hover);
    });

    // Hovering a historical agent message transfers the exclusive action bar to turn 1
    // and cross-fades turn 1 in while fading the latest turn (turn 2) out.
    pane.update(visual_cx, |pane, cx| {
        pane.set_message_row_hover(
            "assistant-a1".into(),
            MessageActionTarget::AgentTurn(1),
            true,
            cx,
        );
    });

    visual_cx.run_until_parked();

    pane.read_with(visual_cx, |pane, _| {
        assert_eq!(
            pane.active_action_target(),
            Some(MessageActionTarget::AgentTurn(1))
        );
    });

    // Mid-flight: spring fade schedules frames and both rows are mounted during cross-fade.
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(45));

    let mid_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        mid_callbacks > 0,
        "action bar fade spring should schedule frames mid-flight"
    );
    assert!(
        visual_cx
            .debug_bounds("turn-actions:turn-footer-1")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("turn-actions:turn-footer-2")
            .is_some()
    );

    // Once settled, turn 1 is visible, latest turn 2 is hidden, and no idle frames remain.
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    let settled_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(
        settled_callbacks, 0,
        "settled action fade spring must not schedule idle frames"
    );
    assert!(
        visual_cx
            .debug_bounds("turn-actions:turn-footer-1")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("turn-actions:turn-footer-2")
            .is_none()
    );

    // Moving from assistant body to footer within turn 1 survives out-of-order leave with 0 redraws.
    let renders_before_same_turn_move = pane.read_with(visual_cx, |pane, _| pane.render_count());

    pane.update(visual_cx, |pane, cx| {
        pane.set_message_row_hover(
            "turn-footer-1".into(),
            MessageActionTarget::AgentTurn(1),
            true,
            cx,
        );

        pane.set_message_row_hover(
            "assistant-a1".into(),
            MessageActionTarget::AgentTurn(1),
            false,
            cx,
        );
    });

    visual_cx.run_until_parked();

    pane.read_with(visual_cx, |pane, _| {
        assert_eq!(
            pane.active_action_target(),
            Some(MessageActionTarget::AgentTurn(1))
        );
        assert_eq!(pane.render_count(), renders_before_same_turn_move);
    });

    // Leaving historical turn 1 restores the latest message's action bar.
    pane.update(visual_cx, |pane, cx| {
        pane.set_message_row_hover(
            "turn-footer-1".into(),
            MessageActionTarget::AgentTurn(1),
            false,
            cx,
        );
    });

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    pane.read_with(visual_cx, |pane, _| {
        assert_eq!(
            pane.active_action_target(),
            Some(MessageActionTarget::AgentTurn(2))
        );
    });

    assert!(
        visual_cx
            .debug_bounds("turn-actions:turn-footer-2")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("turn-actions:turn-footer-1")
            .is_none()
    );

    // Hovering a historical user bubble also hides the latest agent footer while fading in copy.
    pane.update(visual_cx, |pane, cx| {
        pane.set_message_row_hover(
            "user-u1".into(),
            MessageActionTarget::User("user-u1".into()),
            true,
            cx,
        );
    });

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    pane.read_with(visual_cx, |pane, _| {
        assert_eq!(
            pane.active_action_target(),
            Some(MessageActionTarget::User("user-u1".into()))
        );
    });

    assert!(visual_cx.debug_bounds("user-actions:user-u1").is_some());
    assert!(
        visual_cx
            .debug_bounds("turn-actions:turn-footer-2")
            .is_none()
    );

    // Leaving the historical user bubble restores the latest agent footer.
    pane.update(visual_cx, |pane, cx| {
        pane.set_message_row_hover(
            "user-u1".into(),
            MessageActionTarget::User("user-u1".into()),
            false,
            cx,
        );
    });

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("user-actions:user-u1").is_none());
    assert!(
        visual_cx
            .debug_bounds("turn-actions:turn-footer-2")
            .is_some()
    );

    // Sending a new optimistic user prompt clears the previous turn footer pin without keeping
    // the new user bubble's action bar always visible; hovering it still reveals its actions.
    pane.update(visual_cx, |pane, cx| {
        pane.push_optimistic_user_message(
            "Third question".to_string(),
            Some("Working...".into()),
            cx,
        );
    });

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    let latest_user_key = pane.read_with(visual_cx, |pane, _| {
        assert_eq!(pane.latest_action_row_index(), None);
        assert_eq!(pane.active_action_target(), None);

        match pane.rows().get(6).map(|row| row.as_ref()) {
            Some(PreparedRow::UserMessage(user)) => user.key.clone(),
            other => panic!("expected optimistic user row at index 6, got {other:?}"),
        }
    });

    let latest_user_selector: &'static str =
        Box::leak(format!("user-actions:{latest_user_key}").into_boxed_str());

    assert!(visual_cx.debug_bounds(latest_user_selector).is_none());
    assert!(
        visual_cx
            .debug_bounds("turn-actions:turn-footer-2")
            .is_none()
    );

    pane.update(visual_cx, |pane, cx| {
        pane.set_message_row_hover(
            latest_user_key.clone(),
            MessageActionTarget::User(latest_user_key.clone()),
            true,
            cx,
        );
    });

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    pane.read_with(visual_cx, |pane, _| {
        assert_eq!(
            pane.active_action_target(),
            Some(MessageActionTarget::User(latest_user_key.clone()))
        );
    });

    assert!(visual_cx.debug_bounds(latest_user_selector).is_some());

    pane.update(visual_cx, |pane, cx| {
        pane.set_message_row_hover(
            latest_user_key.clone(),
            MessageActionTarget::User(latest_user_key),
            false,
            cx,
        );
    });

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds(latest_user_selector).is_none());
}

#[gpui::test]
async fn chat_view_keeps_working_shimmer_until_normal_stop_and_inserts_interrupted_on_cancel(
    cx: &mut TestAppContext,
) {
    let (chat_id, pane, visual_cx) = mount_chat_view(cx, "chat-work-and-interrupt", "NiuMaDev");

    // Turn 1: tool call already Completed, yet agent is still actively prompting.
    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    user_item("u1", 1, "Run diagnostics", 1_750_000_000_000),
                    tool_item(
                        "t1",
                        1,
                        ToolCallType::Read,
                        ToolCallStatus::Completed,
                        "Read Cargo.toml",
                        None,
                        1_750_000_001_000,
                    ),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Prompting,
                    title: "Work".to_string(),
                    active_turn_started_at_ms: Some(1_750_000_000_000),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    pane.read_with(visual_cx, |pane, _| {
        assert_eq!(
            pane.row_count(),
            2,
            "streaming WorkGroup owns the bottom status without duplicating PendingStatus"
        );

        match pane.rows()[1].as_ref() {
            PreparedRow::WorkGroup(work) => {
                assert!(
                    work.streaming,
                    "trailing WorkGroup must stay streaming while turn is active"
                );
                assert_eq!(work.outcome, None);
                assert_eq!(work.ended_at_ms, None);
            }
            other => panic!("expected streaming WorkGroup at row 1, got {other:?}"),
        }
    });

    // Normal completion transitions the WorkGroup to settled Completed (`Worked for ...`).
    pane.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 1,
                to_revision: 2,
                ops: vec![
                    ViewOp::SpliceItems {
                        from_index: 2,
                        delete_count: 0,
                        items: vec![turn_status_span(
                            "ts1",
                            1,
                            TurnOutcome::Completed,
                            1_750_000_000_000,
                            1_750_000_006_000,
                        )],
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Phase(ChatPhase::Ready),
                    },
                ],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    pane.read_with(visual_cx, |pane, _| {
        match pane.rows()[1].as_ref() {
            PreparedRow::WorkGroup(work) => {
                assert!(!work.streaming);
                assert_eq!(work.outcome, Some(TurnOutcome::Completed));
                assert_eq!(work.ended_at_ms, Some(1_750_000_006_000));
            }
            other => panic!("expected settled WorkGroup at row 1, got {other:?}"),
        }

        assert!(
            !pane
                .rows()
                .iter()
                .any(|row| matches!(row.as_ref(), PreparedRow::TurnInterrupted(_)))
        );
    });

    // Turn 2: interrupted mid-work settles WorkGroup as Cancelled (not Worked for) and inserts Interrupted row.
    pane.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 2,
                to_revision: 3,
                ops: vec![
                    ViewOp::SpliceItems {
                        from_index: 3,
                        delete_count: 0,
                        items: vec![
                            user_item("u2", 2, "Long task", 1_750_000_010_000),
                            tool_item(
                                "t2",
                                2,
                                ToolCallType::Execute,
                                ToolCallStatus::InProgress,
                                "cargo test",
                                None,
                                1_750_000_011_000,
                            ),
                            turn_status_span(
                                "ts2",
                                2,
                                TurnOutcome::Cancelled,
                                1_750_000_010_000,
                                1_750_000_015_000,
                            ),
                        ],
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Phase(ChatPhase::Ready),
                    },
                ],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    pane.read_with(visual_cx, |pane, _| {
        assert!(matches!(
            pane.rows()[3].as_ref(),
            PreparedRow::WorkGroup(work)
                if !work.streaming && work.outcome == Some(TurnOutcome::Cancelled)
        ));
        assert!(matches!(
            pane.rows()[4].as_ref(),
            PreparedRow::TurnInterrupted(row) if row.turn == 2
        ));
    });

    assert!(
        visual_cx
            .debug_bounds("turn-interrupted:turn-interrupted-2")
            .is_some(),
        "Interrupted message row must render after cancellation"
    );

    // Turn 3: interrupted before any tool or assistant output still inserts Interrupted row.
    pane.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 3,
                to_revision: 4,
                ops: vec![
                    ViewOp::SpliceItems {
                        from_index: 6,
                        delete_count: 0,
                        items: vec![
                            user_item("u3", 3, "Cancel right away", 1_750_000_020_000),
                            turn_status_span(
                                "ts3",
                                3,
                                TurnOutcome::Cancelled,
                                1_750_000_020_000,
                                1_750_000_021_000,
                            ),
                        ],
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Phase(ChatPhase::Ready),
                    },
                ],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("turn-interrupted:turn-interrupted-3")
            .is_some(),
        "Interrupted row must render even when cancelled before output"
    );
}

#[test]
fn imara_diff_computes_hunks_separators_shared_cache_and_bounds() {
    clear_diff_cache();

    let mut old_lines = Vec::new();
    let mut new_lines = Vec::new();

    for idx in 1..=40 {
        old_lines.push(format!("line {idx}"));
        new_lines.push(format!("line {idx}"));
    }

    new_lines[2] = "line 3 edited".to_string();
    new_lines[35] = "line 36 edited".to_string();

    new_lines.push("line 41 added".to_string());

    let diff = ToolDiff {
        path: "src/engine.rs".to_string(),
        old_text: Some(old_lines.join("\n")),
        new_text: new_lines.join("\n"),
        change_type: Some(ToolDiffChangeType::Edited),
        truncated: None,
        precomputed: None,
    };

    let summary = compute_tool_diff_summary(&diff);

    assert_eq!(summary.added, 3);
    assert_eq!(summary.deleted, 2);
    assert!(
        summary
            .lines
            .iter()
            .any(|line| matches!(line.ty, DiffLineType::HunkSeparator { omitted } if omitted > 15)),
        "distant hunks must emit a collapsed hunk separator with omitted count"
    );

    let patch = summary.to_unified_patch();

    assert!(patch.starts_with("--- a/src/engine.rs\n+++ b/src/engine.rs\n"));
    assert!(patch.contains("@@ "));
    assert!(patch.contains("-line 3\n+line 3 edited\n"));
    assert!(patch.contains("+line 41 added\n"));

    // Grouping a turn with one edited ToolDiff computes WorkGroup and TurnDiffSummary through the
    // shared cache, reusing the exact `Arc<Vec<DiffPreviewLine>>` without recomputing.
    let before = diff_cache_stats();

    let mut grouper = TranscriptGrouper::new();

    let items = vec![
        user_item("u1", 1, "Edit engine", 1_750_000_000_000),
        tool_item(
            "t1",
            1,
            ToolCallType::Edit,
            ToolCallStatus::Completed,
            "Edit src/engine.rs",
            Some(vec![diff]),
            1_750_000_001_000,
        ),
        assistant_item("a1", 1, "Updated engine.", false, 1_750_000_002_000),
    ];

    grouper.reconcile(&items, &[], false);

    let after = diff_cache_stats();

    assert!(
        after.hits >= before.hits + 2,
        "WorkGroup and TurnDiffSummary must hit the shared diff cache"
    );

    let work_lines = grouper
        .rows()
        .iter()
        .find_map(|row| match row.as_ref() {
            PreparedRow::WorkGroup(wg) => wg
                .semantic_groups
                .iter()
                .flat_map(|sg| &sg.steps)
                .find_map(|step| match step {
                    WorkStep::Edit { summary, .. } => Some(Arc::clone(&summary.lines)),
                    _ => None,
                }),
            _ => None,
        })
        .expect("WorkGroup edit step");

    let footer_lines = grouper
        .rows()
        .iter()
        .find_map(|row| match row.as_ref() {
            PreparedRow::TurnFooter(footer) => footer
                .diff_files
                .first()
                .map(|file| Arc::clone(&file.lines)),
            _ => None,
        })
        .expect("TurnFooter diff file");

    assert!(
        Arc::ptr_eq(&work_lines, &footer_lines),
        "WorkGroup and TurnDiffSummary must share the cached Arc line buffer"
    );

    // Push past DIFF_CACHE_CAPACITY and verify the LRU bound holds strictly.
    for idx in 0..(DIFF_CACHE_CAPACITY + 24) {
        let unique = ToolDiff {
            path: format!("src/file_{idx}.rs"),
            old_text: Some(format!("old {idx}")),
            new_text: format!("new {idx}"),
            change_type: Some(ToolDiffChangeType::Edited),
            truncated: None,
            precomputed: None,
        };

        let _ = compute_tool_diff_summary(&unique);
    }

    assert_eq!(diff_cache_stats().len, DIFF_CACHE_CAPACITY);
}

#[gpui::test]
async fn diff_card_caps_initial_lines_at_160_expands_and_copies_patch(cx: &mut TestAppContext) {
    let (chat_id, pane, visual_cx) = mount_chat_view(cx, "chat-diff-card", "NiuMaDev");

    let copied = Arc::new(Mutex::new(Vec::<String>::new()));
    let copied_clone = Arc::clone(&copied);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event: &ChatViewEvent, _cx| {
            if let ChatViewEvent::CopyText(text) = event {
                copied_clone.lock().push(text.to_string());
            }
        })
        .detach();
    });

    let added_lines: Vec<String> = (1..=220)
        .map(|n| format!("pub fn line_{n}() {{}}"))
        .collect();

    let large_diff = ToolDiff {
        path: "src/large.rs".to_string(),
        old_text: None,
        new_text: added_lines.join("\n"),
        change_type: Some(ToolDiffChangeType::Added),
        truncated: None,
        precomputed: None,
    };

    let small_diff = ToolDiff {
        path: "src/small.rs".to_string(),
        old_text: Some("pub fn old_name() {}\n".to_string()),
        new_text: "pub fn new_name() {}\n".to_string(),
        change_type: Some(ToolDiffChangeType::Edited),
        truncated: None,
        precomputed: None,
    };

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 3,
                    total_items: 3,
                },
                items: vec![
                    user_item("u1", 1, "Generate large file", 1_750_000_000_000),
                    tool_item(
                        "t1",
                        1,
                        ToolCallType::Edit,
                        ToolCallStatus::Completed,
                        "Create src/large.rs",
                        Some(vec![large_diff, small_diff]),
                        1_750_000_001_000,
                    ),
                    assistant_item("a1", 1, "Done.", false, 1_750_000_002_000),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Large Diff".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let footer_key = pane.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::TurnFooter(footer) => Some(footer.key.clone()),
                _ => None,
            })
            .expect("turn footer key")
    });

    assert_eq!(footer_key.as_ref(), "turn-footer-1");

    // Review button opens both the TurnDiffSummary and every file DiffCard.
    pane.update(visual_cx, |pane, cx| {
        pane.review_diff_footer(footer_key.clone(), cx);
    });

    visual_cx.run_until_parked();

    // Advance the CollapsibleReveal spring to settled open height.
    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();
    }

    assert_eq!(INITIAL_VISIBLE_DIFF_LINES, 160);
    assert!(
        visual_cx
            .debug_bounds("diff-card:turn-footer-1-file-0")
            .is_some(),
        "DiffCard must mount when TurnDiffSummary file is expanded"
    );

    let expand_bounds = visual_cx
        .debug_bounds("diff-expand:turn-footer-1-file-0")
        .expect("diff expand bar must appear for diffs over 160 lines");

    click_debug(visual_cx, "diff-copy:turn-footer-1-file-1");

    {
        let patches = copied.lock();

        assert_eq!(patches.len(), 1);
        assert!(patches[0].contains("--- a/src/small.rs"));
        assert!(patches[0].contains("+++ b/src/small.rs"));
        assert!(patches[0].contains("-pub fn old_name() {}"));
        assert!(patches[0].contains("+pub fn new_name() {}"));
    }

    visual_cx.simulate_click(expand_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("diff-collapse:turn-footer-1-file-0")
            .is_some(),
        "clicking expand must reveal all diff lines and swap to collapse bar"
    );
}

#[gpui::test]
fn diff_body_culls_offscreen_lines_and_reuses_shaped_line_cache(cx: &mut TestAppContext) {
    clear_diff_shaped_line_cache();

    cx.update(|cx| {
        nmd_ui::init(cx, WindowAppearance::Dark);
        nmd_i18n::UiLocale::init(cx, ResolvedLocale::En);
    });

    let chat_id = ChatId::from("chat-diff-culling");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let lines: Vec<String> = (1..=600)
        .map(|idx| format!("pub const ROW_{idx:04}: usize = {idx};"))
        .collect();

    let huge_diff = ToolDiff {
        path: "src/culled_diff.rs".to_string(),
        old_text: None,
        new_text: lines.join("\n"),
        change_type: Some(ToolDiffChangeType::Added),
        truncated: None,
        precomputed: None,
    };

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 3,
                    total_items: 3,
                },
                items: vec![
                    user_item("u1", 1, "Add 600 constants", 1_750_000_000_000),
                    tool_item(
                        "t1",
                        1,
                        ToolCallType::Edit,
                        ToolCallStatus::Completed,
                        "Write src/culled_diff.rs",
                        Some(vec![huge_diff]),
                        1_750_000_001_000,
                    ),
                    assistant_item("a1", 1, "Added 600 rows.", false, 1_750_000_002_000),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Culling".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let footer_key = pane.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::TurnFooter(footer) => Some(footer.key.clone()),
                _ => None,
            })
            .expect("footer key")
    });

    pane.update(visual_cx, |pane, cx| {
        pane.review_diff_footer(footer_key.clone(), cx);
        pane.toggle_diff_body(SharedString::from(format!("{footer_key}-file-0")), cx);
    });

    visual_cx.run_until_parked();

    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();
    }

    // Clear the cache once settled so we measure a single steady-state paint of the 600-line diff.
    visual_cx.update(|window, cx| {
        clear_diff_shaped_line_cache();

        window.refresh();
        window.simulate_next_frame(cx);
    });

    visual_cx.run_until_parked();

    let painted_count = visual_cx.update(|_window, _cx| diff_shaped_line_cache_len());

    assert!(
        painted_count > 0 && painted_count <= 80,
        "viewport culling must shape only visible rows of a 600-line diff, shaped {painted_count}"
    );

    visual_cx.update(|window, cx| {
        window.refresh();
        window.simulate_next_frame(cx);
    });

    visual_cx.run_until_parked();

    let after_repaint = visual_cx.update(|_window, _cx| diff_shaped_line_cache_len());

    assert_eq!(
        after_repaint, painted_count,
        "subsequent repaint at same scroll offset must reuse cached ShapedLines"
    );
}

#[test]
fn syntax_highlight_enforces_streaming_size_bounds_theme_mapping_and_lru_caps() {
    clear_highlight_cache();

    let light_theme = Theme::default_light();
    let dark_theme = Theme::default_dark();

    assert_ne!(
        resolve_syntax_theme(&light_theme),
        resolve_syntax_theme(&dark_theme)
    );

    // 1. Streaming unclosed code fence must stay plain text and enqueue zero jobs.
    let lang = SharedString::from("rust");
    let sample = SharedString::from("pub fn greet(name: &str) -> usize {\n    name.len()\n}");

    let mut pending = Vec::new();

    assert!(
        peek_or_queue_code_highlight(Some(&lang), &sample, false, &light_theme, &mut pending)
            .is_none()
    );
    assert!(
        pending.is_empty(),
        "unclosed streaming code block must never schedule syntax highlighting"
    );

    // 2. Oversized block (> 128 KiB) must fall back to plain text without enqueueing.
    let huge_code =
        SharedString::from("let x = 1;\n".repeat((MAX_HIGHLIGHT_BLOCK_BYTES / 10) + 64));

    assert!(huge_code.len() > MAX_HIGHLIGHT_BLOCK_BYTES);
    assert!(
        peek_or_queue_code_highlight(Some(&lang), &huge_code, true, &light_theme, &mut pending)
            .is_none()
    );
    assert!(
        pending.is_empty(),
        "code block above 128 KiB must fall back to plain text"
    );

    // 3. Closed normal Rust block highlights cleanly with valid UTF-8 byte ranges.
    let theme_name = resolve_syntax_theme(&dark_theme);
    let runs = highlight_code_blocking("rust", sample.as_ref(), theme_name);

    assert!(
        !runs.is_empty(),
        "Rust snippet must produce colored highlight spans"
    );

    for (range, _) in runs.iter() {
        assert!(range.start < range.end);
        assert!(range.end <= sample.len());
        assert!(sample.is_char_boundary(range.start));
        assert!(sample.is_char_boundary(range.end));
    }

    // 4. Single line > 4 KiB is skipped to plain text while normal lines still highlight.
    let long_line = format!(
        "let s = \"{}\";\n",
        "a".repeat(MAX_HIGHLIGHT_LINE_BYTES + 64)
    );

    let mixed = format!("fn before() {{}}\n{long_line}fn after() {{}}");
    let mixed_runs = highlight_code_blocking("rust", &mixed, theme_name);

    let long_start = "fn before() {}\n".len();
    let long_end = long_start + long_line.len();

    assert!(!mixed_runs.is_empty());
    assert!(
        mixed_runs
            .iter()
            .all(|(range, _)| range.end <= long_start || range.start >= long_end),
        "single line exceeding 4 KiB must stay plain text"
    );

    // 5. Cache strictly obeys both 200-entry and 4 MiB bounds.
    clear_highlight_cache();

    for idx in 0..(MAX_HIGHLIGHT_CACHE_ENTRIES + 30) {
        let code = format!("pub const VALUE_{idx}: usize = {idx};");
        let _ = highlight_code_blocking("rust", &code, theme_name);
    }

    let stats = highlight_cache_stats();

    assert_eq!(stats.entries, MAX_HIGHLIGHT_CACHE_ENTRIES);
    assert!(stats.total_bytes <= MAX_HIGHLIGHT_CACHE_BYTES);
}

#[gpui::test]
async fn chat_view_lazy_highlights_closed_code_blocks_and_diffs_in_background(
    cx: &mut TestAppContext,
) {
    cx.background_executor.allow_parking();

    clear_highlight_cache();

    cx.update(|cx| {
        nmd_ui::init(cx, WindowAppearance::Dark);
        nmd_i18n::UiLocale::init(cx, ResolvedLocale::En);
    });

    let chat_id = ChatId::from("chat-syntax-highlight");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let diff = ToolDiff {
        path: "src/highlight_target.rs".to_string(),
        old_text: Some("pub fn old_value() -> i32 { 1 }\n".to_string()),
        new_text: "pub fn new_value() -> i32 { 42 }\n".to_string(),
        change_type: Some(ToolDiffChangeType::Edited),
        truncated: None,
        precomputed: None,
    };

    let markdown = "Here is the snippet:\n\n```rust\npub fn answer() -> u32 {\n    42\n}\n```";

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 3,
                    total_items: 3,
                },
                items: vec![
                    user_item("u1", 1, "Show Rust code", 1_750_000_000_000),
                    tool_item(
                        "t1",
                        1,
                        ToolCallType::Edit,
                        ToolCallStatus::Completed,
                        "Edit src/highlight_target.rs",
                        Some(vec![diff]),
                        1_750_000_001_000,
                    ),
                    assistant_item("a1", 1, markdown, false, 1_750_000_002_000),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Syntax".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let footer_key = pane.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::TurnFooter(footer) => Some(footer.key.clone()),
                _ => None,
            })
            .expect("footer key")
    });

    pane.update(visual_cx, |pane, cx| {
        pane.review_diff_footer(footer_key, cx);
    });

    for _ in 0..80 {
        visual_cx.run_until_parked();

        if is_highlight_engine_loaded() && highlight_cache_stats().entries >= 2 {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(
        is_highlight_engine_loaded(),
        "background syntect engine must load lazily on first closed code block/diff"
    );
    assert!(
        highlight_cache_stats().entries >= 2,
        "both closed Rust code block and expanded Rust DiffCard must populate highlight cache"
    );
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

#[gpui::test]
async fn chat_view_docks_plan_bar_only_when_inline_plan_card_scrolls_out_of_view(
    cx: &mut TestAppContext,
) {
    let (chat_id, pane, visual_cx) = mount_chat_view(cx, "chat-plan-dock", "NiuMaDev");

    let docked_events = Arc::new(Mutex::new(Vec::<bool>::new()));
    let docked_sink = Arc::clone(&docked_events);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event, _cx| {
            if let ChatViewEvent::PlanDockedChanged { docked, .. } = event {
                docked_sink.lock().push(*docked);
            }
        })
        .detach();
    });

    let plan = vec![
        PlanStep {
            content: "Analyze task".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        },
        PlanStep {
            content: "Stream long response".to_string(),
            status: PlanStepStatus::InProgress,
            priority: None,
        },
    ];

    let mut items = Vec::new();

    for turn in 1..=10u32 {
        items.push(user_item(
            &format!("u-{turn}"),
            turn,
            &format!("History prompt {turn}"),
            1000 + u64::from(turn) * 100,
        ));

        items.push(assistant_item(
            &format!("a-{turn}"),
            turn,
            &format!("History reply {turn}\n\nParagraph two for spacing.\n\nParagraph three."),
            false,
            1050 + u64::from(turn) * 100,
        ));
    }

    items.push(user_item("u-latest", 11, "Latest prompt", 5000));
    items.push(assistant_item("a-latest", 11, "Short reply.", true, 5100));

    let total_items = items.len();

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: total_items,
                    total_items,
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Prompting,
                    title: "Plan Dock".to_string(),
                    plan,
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("inline-plan-card").is_some(),
        "inline PlanCard must be visible initially"
    );
    assert!(
        !pane.read_with(visual_cx, |pane, _| pane.is_plan_docked()),
        "PlanBar must stay undocked while inline PlanCard is in view"
    );

    // Push a long response that scrolls the inline PlanCard above the viewport.
    let long_chunk = (0..60)
        .map(|i| format!("\n\nStreaming paragraph {i}: detailed architecture notes and checks."))
        .collect::<String>();

    pane.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 1,
                to_revision: 2,
                ops: vec![ViewOp::AppendText {
                    item_id: TranscriptItemId::from("a-latest"),
                    delta: long_chunk,
                }],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(
        pane.read_with(visual_cx, |pane, _| pane.is_plan_docked()),
        "PlanBar must dock once long output pushes inline PlanCard above the viewport"
    );

    // Scroll to the top of history so the inline PlanCard is below the viewport.
    pane.update(visual_cx, |pane, cx| {
        pane.scroll_to_top(cx);
    });

    visual_cx.run_until_parked();

    assert!(
        pane.read_with(visual_cx, |pane, _| pane.is_plan_docked()),
        "PlanBar must remain docked when inline PlanCard is below the viewport"
    );

    // Completing all steps while still Prompting keeps the inline PlanCard and docked PlanBar live.
    let completed_plan = vec![
        PlanStep {
            content: "Analyze task".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        },
        PlanStep {
            content: "Stream long response".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        },
    ];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 2,
                to_revision: 3,
                ops: vec![ViewOp::ReplaceSlot {
                    slot: ViewSlotPatch::Plan(completed_plan.clone()),
                }],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(
        pane.read_with(visual_cx, |pane, _| pane.inline_plan_row_index().is_some()),
        "inline PlanCard must stay mounted while the turn is still streaming"
    );
    assert!(
        pane.read_with(visual_cx, |pane, _| pane.is_plan_docked()),
        "PlanBar must remain docked while scrolled away from an active turn's completed PlanCard"
    );

    // Settling the turn collapses the live PlanCard into a plan chip and undocks PlanBar.
    pane.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 3,
                to_revision: 4,
                ops: vec![
                    ViewOp::SetStreaming {
                        item_id: TranscriptItemId::from("a-latest"),
                        streaming: false,
                    },
                    ViewOp::SpliceItems {
                        from_index: total_items,
                        delete_count: 0,
                        items: vec![TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
                            id: TranscriptItemId::from("ts-latest"),
                            turn: 11,
                            status: TurnOutcome::Completed,
                            started_at_ms: 5000,
                            ended_at_ms: 5600,
                            duration_ms: 600,
                            plan: Some(completed_plan),
                            created_at_ms: 5600,
                        }))],
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Phase(ChatPhase::Ready),
                    },
                ],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(
        pane.read_with(visual_cx, |pane, _| pane.inline_plan_row_index().is_none()),
        "inline PlanCard must unmount once the turn settles"
    );
    assert!(
        !pane.read_with(visual_cx, |pane, _| pane.is_plan_docked()),
        "PlanBar must undock once the turn settles"
    );
    assert!(
        docked_events.lock().as_slice() == [true, false],
        "expected PlanDockedChanged transitions [true, false], got {:?}",
        docked_events.lock().as_slice()
    );
}

#[gpui::test]
async fn chat_view_work_group_and_diff_collapsibles_animate_smoothly_and_unmount_on_collapse(
    cx: &mut TestAppContext,
) {
    let (chat_id, pane, visual_cx) = mount_chat_view(cx, "chat-collapsible-anim", "NiuMaDev");

    let diff = ToolDiff {
        path: "src/lib.rs".to_string(),
        old_text: Some("fn before() {}\n".to_string()),
        new_text: "fn after() {}\n".to_string(),
        change_type: Some(ToolDiffChangeType::Edited),
        truncated: None,
        precomputed: None,
    };

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 4,
                    total_items: 4,
                },
                items: vec![
                    user_item("u1", 1, "Run checks and edit lib.rs", 1_750_000_000_000),
                    tool_item(
                        "t1",
                        1,
                        ToolCallType::Execute,
                        ToolCallStatus::Completed,
                        "cargo test",
                        None,
                        1_750_000_001_000,
                    ),
                    tool_item(
                        "t2",
                        1,
                        ToolCallType::Edit,
                        ToolCallStatus::Completed,
                        "Edit src/lib.rs",
                        Some(vec![diff]),
                        1_750_000_002_000,
                    ),
                    assistant_item("a1", 1, "All checks passed.", false, 1_750_000_003_000),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Collapsibles".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let (work_key, sg_ids, step_ids, footer_key) = pane.read_with(visual_cx, |pane, _| {
        let (work, sg_ids, step_ids) = pane
            .rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::WorkGroup(wg) => {
                    let sgs: Vec<SharedString> =
                        wg.semantic_groups.iter().map(|g| g.id.clone()).collect();

                    let steps: Vec<SharedString> = wg
                        .semantic_groups
                        .iter()
                        .flat_map(|g| g.steps.iter())
                        .filter_map(|s| match s {
                            WorkStep::Command { id, .. }
                            | WorkStep::Edit { id, .. }
                            | WorkStep::GenericTool { id, .. } => Some(id.clone()),
                            _ => None,
                        })
                        .collect();

                    Some((wg.key.clone(), sgs, steps))
                }
                _ => None,
            })
            .expect("work group key");

        let footer = pane
            .rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::TurnFooter(tf) => Some(tf.key.clone()),
                _ => None,
            })
            .expect("turn footer key");

        (work, sg_ids, step_ids, footer)
    });

    assert_eq!(sg_ids.len(), 2, "expected Explore + Edit semantic groups");
    assert!(!step_ids.is_empty());

    let work_reveal_selector: &'static str =
        Box::leak(format!("work-group-reveal:{work_key}").into_boxed_str());

    let sg0_reveal_selector: &'static str =
        Box::leak(format!("semantic-group-reveal:{}", sg_ids[0]).into_boxed_str());

    let sg1_reveal_selector: &'static str =
        Box::leak(format!("semantic-group-reveal:{}", sg_ids[1]).into_boxed_str());

    let step0_reveal_selector: &'static str =
        Box::leak(format!("tool-step-reveal:{}", step_ids[0]).into_boxed_str());

    let footer_reveal_selector: &'static str =
        Box::leak(format!("diff-footer-reveal:{footer_key}").into_boxed_str());

    let file0_reveal_selector: &'static str =
        Box::leak(format!("diff-file-reveal:{footer_key}-file-0").into_boxed_str());

    assert!(visual_cx.debug_bounds(work_reveal_selector).is_none());
    assert!(visual_cx.debug_bounds(footer_reveal_selector).is_none());

    // Expand WorkGroup and verify intermediate animated height before settling.
    pane.update(visual_cx, |pane, cx| {
        pane.toggle_work_group(work_key.clone(), cx);
    });

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(50));

    let frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        frames > 0,
        "WorkGroup expand must schedule animation frames"
    );

    let mid_work_h = f32::from(
        visual_cx
            .debug_bounds(work_reveal_selector)
            .expect("mid-expand work group reveal bounds")
            .size
            .height,
    );

    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();
    }

    let full_work_h = f32::from(
        visual_cx
            .debug_bounds(work_reveal_selector)
            .expect("settled work group reveal bounds")
            .size
            .height,
    );

    assert!(
        mid_work_h > 1.0 && mid_work_h < full_work_h,
        "WorkGroup height must animate smoothly: mid={mid_work_h}, full={full_work_h}"
    );
    assert!(
        visual_cx.debug_bounds(sg0_reveal_selector).is_none()
            && visual_cx.debug_bounds(sg1_reveal_selector).is_none(),
        "expanding WorkGroup must keep all child semantic groups collapsed"
    );

    // Expanding a single semantic group opens only that clicked group, keeping siblings and steps collapsed.
    pane.update(visual_cx, |pane, cx| {
        pane.toggle_semantic_group(sg_ids[0].clone(), cx);
    });

    visual_cx.run_until_parked();

    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();
    }

    assert!(
        visual_cx.debug_bounds(sg0_reveal_selector).is_some(),
        "clicked semantic group must expand"
    );
    assert!(
        visual_cx.debug_bounds(sg1_reveal_selector).is_none(),
        "sibling semantic group must stay collapsed"
    );
    assert!(
        visual_cx.debug_bounds(step0_reveal_selector).is_none(),
        "child tool step must stay collapsed until clicked"
    );

    // Collapse WorkGroup: stays mounted mid-exit and unmounts after EXIT_DURATION.
    pane.update(visual_cx, |pane, cx| {
        pane.toggle_work_group(work_key.clone(), cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds(work_reveal_selector).is_some(),
        "WorkGroup must stay mounted while collapsing"
    );

    visual_cx
        .background_executor
        .advance_clock(CollapsibleMotion::EXIT_DURATION + Duration::from_millis(60));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds(work_reveal_selector).is_none(),
        "WorkGroup subtree must unmount after collapse finishes"
    );

    // Expand and collapse TurnFooter diff summary smoothly without auto-expanding child files.
    pane.update(visual_cx, |pane, cx| {
        pane.toggle_diff_footer(footer_key.clone(), cx);
    });

    visual_cx.run_until_parked();

    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();
    }

    let full_footer_h = f32::from(
        visual_cx
            .debug_bounds(footer_reveal_selector)
            .expect("settled diff footer reveal bounds")
            .size
            .height,
    );

    assert!(full_footer_h > 20.0);
    assert!(
        visual_cx.debug_bounds(file0_reveal_selector).is_none(),
        "expanding TurnFooter summary must keep per-file DiffCards collapsed"
    );

    pane.update(visual_cx, |pane, cx| {
        pane.toggle_diff_footer(footer_key, cx);
    });

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(CollapsibleMotion::EXIT_DURATION + Duration::from_millis(60));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds(footer_reveal_selector).is_none(),
        "TurnFooter file list must unmount after collapse finishes"
    );
}

#[gpui::test]
async fn chat_view_streaming_text_fades_smoothly_settles_and_respects_reduce_motion(
    cx: &mut TestAppContext,
) {
    use nmd_ui::init as init_ui;

    cx.update(|cx| {
        init_ui(cx, WindowAppearance::Light);
        nmd_i18n::UiLocale::init(cx, ResolvedLocale::En);
    });

    let chat_id = ChatId::from("chat-stream-fade");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    // 1. Historical snapshot must render settled with zero fade and zero animation frames.
    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    user_item("u1", 1, "Explain streaming", 1_750_000_000_000),
                    assistant_item(
                        "a1",
                        1,
                        "Historical settled reply.",
                        false,
                        1_750_000_001_000,
                    ),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Stream Fade".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p
            .registered_min_fade_alpha("assistant-a1")),
        None,
        "historical messages must never fade in on snapshot load"
    );

    let idle_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(idle_frames, 0, "settled history must schedule zero frames");

    // 2. Live streaming assistant message + appended burst fades smoothly across frames.
    pane.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 1,
                to_revision: 2,
                ops: vec![
                    ViewOp::SpliceItems {
                        from_index: 2,
                        delete_count: 0,
                        items: vec![
                            user_item("u2", 2, "Stream a reply", 1_750_000_010_000),
                            assistant_item("a2", 2, "Hello `code` ", true, 1_750_000_011_000),
                        ],
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Phase(ChatPhase::Prompting),
                    },
                ],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    let initial_alpha = pane
        .read_with(visual_cx, |p, _| {
            p.registered_min_fade_alpha("assistant-a2")
        })
        .expect("fresh streaming chunk must be fading in");

    assert!(
        initial_alpha < 0.15,
        "initial streaming alpha should start near 0, got {initial_alpha}"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(80));

    let mid_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(mid_frames > 0, "active fade must schedule animation frames");

    let mid_alpha = pane
        .read_with(visual_cx, |p, _| {
            p.registered_min_fade_alpha("assistant-a2")
        })
        .expect("chunk must still be fading at 80ms");

    assert!(
        mid_alpha > initial_alpha && mid_alpha < 0.99,
        "fade alpha must advance smoothly: initial={initial_alpha}, mid={mid_alpha}"
    );

    // 3. Append final burst and immediately mark SetStreaming(false): tail keeps settling smoothly.
    pane.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 2,
                to_revision: 3,
                ops: vec![
                    ViewOp::AppendText {
                        item_id: TranscriptItemId::from("a2"),
                        delta: "and a longer burst of words streaming smoothly to completion."
                            .to_string(),
                    },
                    ViewOp::SetStreaming {
                        item_id: TranscriptItemId::from("a2"),
                        streaming: false,
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Phase(ChatPhase::Ready),
                    },
                ],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(60));

    let settling_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        settling_frames > 0,
        "tail chunks must continue fading after SetStreaming(false)"
    );
    assert!(
        pane.read_with(visual_cx, |p, _| p
            .registered_min_fade_alpha("assistant-a2"))
            .is_some(),
        "tail burst must still be mid-fade 60ms after SetStreaming(false)"
    );

    // 4. Advance past fade duration + wave stagger -> fully settled with 0 animation frames.
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(320));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p
            .registered_min_fade_alpha("assistant-a2")),
        None,
        "all chunks must settle to full opacity after fade duration"
    );

    let settled_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(
        settled_frames, 0,
        "settled streaming message must stop scheduling animation frames"
    );

    // 5. Under reduce_motion, new streaming text renders at full opacity with zero frames.
    visual_cx.update(|_window, cx| cx.set_reduce_motion(true));

    pane.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 3,
                to_revision: 4,
                ops: vec![ViewOp::SpliceItems {
                    from_index: 4,
                    delete_count: 0,
                    items: vec![assistant_item(
                        "a3",
                        3,
                        "Instant under reduced motion.",
                        true,
                        1_750_000_020_000,
                    )],
                }],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p
            .registered_min_fade_alpha("assistant-a3")),
        None,
        "reduce_motion must skip streaming fade completely"
    );

    let reduced_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(
        reduced_frames, 0,
        "reduce_motion must schedule zero animation frames"
    );
}

#[gpui::test]
async fn chat_view_scrolling_away_and_back_to_bottom_never_retriggers_streaming_fade(
    cx: &mut TestAppContext,
) {
    let (chat_id, pane, visual_cx) =
        mount_chat_view(cx, "chat-stream-fade-scroll-remount", "NiuMaDev");

    let mut items = Vec::new();

    for turn in 1..=25u32 {
        items.push(user_item(
            &format!("u-{turn}"),
            turn,
            "Long conversation prompt to force virtualized scrolling past overdraw",
            u64::from(turn) * 1000,
        ));

        items.push(assistant_item(
            &format!("a-{turn}"),
            turn,
            "Historical assistant response with enough height to push the tail well past overdraw.",
            false,
            u64::from(turn) * 1000 + 500,
        ));
    }

    let base_count = items.len();

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: base_count,
                    total_items: base_count,
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Scroll Fade Regression".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    // Start a live streaming assistant message with a completed prefix block and a trailing line.
    pane.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 1,
                to_revision: 2,
                ops: vec![
                    ViewOp::SpliceItems {
                        from_index: base_count,
                        delete_count: 0,
                        items: vec![assistant_item(
                            "a-tail",
                            26,
                            "First paragraph already stable.\n\nBottom trailing line.",
                            true,
                            1_750_000_050_000,
                        )],
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Phase(ChatPhase::Prompting),
                    },
                ],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(
        pane.read_with(visual_cx, |p, _| p
            .registered_min_fade_alpha("assistant-a-tail"))
            .is_some(),
        "initial live trailing line must fade in"
    );

    // Let the initial fade finish while keeping the item actively streaming (still within stale window).
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(240));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p
            .registered_min_fade_alpha("assistant-a-tail")),
        None,
        "trailing line must settle after fade duration"
    );

    // 1. Rapidly scroll far up (unmounting the bottom row past LIST_OVERDRAW_PX), then snap back to bottom.
    pane.update(visual_cx, |pane, cx| {
        pane.scroll_to_top(cx);
    });

    visual_cx.run_until_parked();

    assert!(
        pane.read_with(visual_cx, |p, _| p.show_scroll_to_bottom()),
        "scrolling to top must move viewport away from tail row"
    );

    pane.update(visual_cx, |pane, cx| {
        pane.scroll_by_wheel(ScrollDelta::Pixels(point(px(0.0), px(-20_000.0))), cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p
            .registered_min_fade_alpha("assistant-a-tail")),
        None,
        "rapidly scrolling back to the bottom must never re-trigger fade-in on settled bottom text"
    );

    let remount_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(
        remount_frames, 0,
        "scrolling back to settled streaming text must schedule zero fade animation frames"
    );

    // 2. Appending a brand-new paragraph while visible at the bottom still fades in smoothly.
    pane.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 2,
                to_revision: 3,
                ops: vec![ViewOp::AppendText {
                    item_id: TranscriptItemId::from("a-tail"),
                    delta: "\n\nFresh third paragraph.".to_string(),
                }],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    let new_para_alpha = pane
        .read_with(visual_cx, |p, _| {
            p.registered_min_fade_alpha("assistant-a-tail")
        })
        .expect("newly streamed paragraph while visible must still fade in");

    assert!(
        new_para_alpha < 0.15,
        "new paragraph fade should start near 0, got {new_para_alpha}"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(240));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    // 3. Stale off-screen text appended while scrolled away must not fade when scrolling back later.
    pane.update(visual_cx, |pane, cx| {
        pane.scroll_to_top(cx);
    });

    visual_cx.run_until_parked();

    pane.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 3,
                to_revision: 4,
                ops: vec![ViewOp::AppendText {
                    item_id: TranscriptItemId::from("a-tail"),
                    delta: "\n\nOffscreen fourth paragraph.".to_string(),
                }],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));

    pane.update(visual_cx, |pane, cx| {
        pane.scroll_by_wheel(ScrollDelta::Pixels(point(px(0.0), px(-20_000.0))), cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p
            .registered_min_fade_alpha("assistant-a-tail")),
        None,
        "stale off-screen streaming text must appear settled without replaying fade-in"
    );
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

#[gpui::test]
fn chat_view_fork_banner_renders_and_emits_open_parent_event(cx: &mut TestAppContext) {
    use nmd_ui::init as init_ui;

    cx.update(|cx| {
        init_ui(cx, WindowAppearance::Light);
        nmd_i18n::UiLocale::init(cx, ResolvedLocale::En);
    });

    let parent_id = ChatId::from("parent-origin");
    let chat_id = ChatId::from("fork-child");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "Workspace",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let opened_parent: Arc<Mutex<Option<ChatId>>> = Arc::new(Mutex::new(None));
    let opened_for_sub = Arc::clone(&opened_parent);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event, _cx| {
            if let ChatViewEvent::OpenParentChat(id) = event {
                *opened_for_sub.lock() = Some(id.clone());
            }
        })
        .detach();
    });

    // Empty forked chat still renders the banner and Open parent button.
    pane.update(visual_cx, |pane, cx| {
        pane.set_fork_info(
            Some(ForkBannerInfo {
                parent_chat_id: parent_id.clone(),
                parent_title: Some(SharedString::from("Origin Thread")),
                parent_available: true,
                forked_from_turn: None,
                forked_from_item_id: None,
            }),
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("fork-context-banner").is_some());

    let open_btn = visual_cx
        .debug_bounds("fork-open-parent-btn")
        .expect("empty fork open parent button");

    visual_cx.simulate_click(open_btn.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(*opened_parent.lock(), Some(parent_id.clone()));

    // Populated forked chat renders banner, boundary divider, and reacts when parent is deleted.
    *opened_parent.lock() = None;

    pane.update(visual_cx, |pane, cx| {
        pane.set_fork_info(
            Some(ForkBannerInfo {
                parent_chat_id: parent_id.clone(),
                parent_title: Some(SharedString::from("Origin Thread")),
                parent_available: true,
                forked_from_turn: Some(1),
                forked_from_item_id: Some(TranscriptItemId::from("s1")),
            }),
            cx,
        );

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                items: vec![
                    user_item("u1", 1, "Inherited question", 1_000),
                    assistant_item("a1", 1, "Inherited answer", false, 2_000),
                    turn_status_item("s1", 1, TurnOutcome::Completed, 3_000),
                ],
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 3,
                    total_items: 3,
                },
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("fork-context-banner").is_some());
    assert!(visual_cx.debug_bounds("fork-boundary-divider").is_some());

    click_debug(visual_cx, "fork-open-parent-btn");

    assert_eq!(*opened_parent.lock(), Some(parent_id.clone()));

    // Deleted parent hides Open parent button while preserving the banner.
    pane.update(visual_cx, |pane, cx| {
        pane.set_fork_info(
            Some(ForkBannerInfo {
                parent_chat_id: parent_id.clone(),
                parent_title: None,
                parent_available: false,
                forked_from_turn: Some(1),
                forked_from_item_id: Some(TranscriptItemId::from("s1")),
            }),
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("fork-context-banner").is_some());
    assert!(visual_cx.debug_bounds("fork-open-parent-btn").is_none());
}

#[gpui::test]
fn chat_view_renders_upgraded_markdown_tables_footnotes_linked_images_and_code_scroll(
    cx: &mut TestAppContext,
) {
    use nmd_ui::init as init_ui;

    cx.update(|cx| {
        init_ui(cx, WindowAppearance::Light);
        nmd_i18n::UiLocale::init(cx, ResolvedLocale::En);
    });

    let chat_id = ChatId::from("chat-markdown-upgrades");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "Workspace",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let opened_urls: Arc<Mutex<Vec<SharedString>>> = Arc::new(Mutex::new(Vec::new()));
    let urls_for_sub = Arc::clone(&opened_urls);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event, _cx| {
            if let ChatViewEvent::OpenUrl(url) = event {
                urls_for_sub.lock().push(url.clone());
            }
        })
        .detach();
    });

    let tiny_png_data = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X2dIAAAAASUVORK5CYII=";
    let long_code = format!("const LONG_LINE: &str = \"{}\";", "x".repeat(220));

    let markdown = format!(
        "See [`chat_view.rs`](https://example.com/chat) and **[bold](https://example.com/bold)** or https://rust-lang.org[^ref].\n\n\
        | ColA | ColB | ColC | ColD | ColE | ColF |\n\
        | :--- | :---: | ---: | :--- | :---: | ---: |\n\
        | one | two | 3 | four | five | 6 |\n\n\
        [![Banner](https://example.com/banner.png)](https://example.com/banner-target)\n\n\
        [![Local]({tiny_png_data})](https://example.com/local-target)\n\n\
        ```rust\n{long_code}\n```\n\n\
        [^ref]: Verified footnote explanation."
    );

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                items: vec![
                    user_item("u1", 1, "Show rich markdown", 1_000),
                    assistant_item("a1", 1, &markdown, false, 2_000),
                ],
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("assistant-a1-table-1").is_some());
    assert!(visual_cx.debug_bounds("assistant-a1-footnotes-5").is_some());

    click_debug(visual_cx, "assistant-a1-ext-img-2");

    click_debug(visual_cx, "assistant-a1-img-link-3");

    assert_eq!(
        *opened_urls.lock(),
        vec![
            SharedString::from("https://example.com/banner-target"),
            SharedString::from("https://example.com/local-target"),
        ]
    );
}

#[gpui::test]
fn chat_view_turn_diff_summary_paginates_beyond_20_files(cx: &mut TestAppContext) {
    use nmd_ui::init as init_ui;

    cx.update(|cx| {
        init_ui(cx, WindowAppearance::Light);
        nmd_i18n::UiLocale::init(cx, ResolvedLocale::En);
    });

    let chat_id = ChatId::from("chat-diff-pagination");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "Workspace",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let diffs: Vec<ToolDiff> = (0..25)
        .map(|idx| ToolDiff {
            path: format!("src/mod_{idx:02}.rs"),
            old_text: Some(format!("pub fn f_{idx}() {{}}\n")),
            new_text: format!("pub fn f_{idx}() -> usize {{ {idx} }}\n"),
            change_type: Some(ToolDiffChangeType::Edited),
            truncated: None,
            precomputed: None,
        })
        .collect();

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                items: vec![
                    user_item("u1", 1, "Refactor 25 modules", 1_000),
                    tool_item(
                        "t1",
                        1,
                        ToolCallType::Edit,
                        ToolCallStatus::Completed,
                        "Edit 25 files",
                        Some(diffs),
                        2_000,
                    ),
                    assistant_item("a1", 1, "Updated all 25 modules.", false, 3_000),
                    turn_status_item("s1", 1, TurnOutcome::Completed, 4_000),
                ],
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 4,
                    total_items: 4,
                },
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    pane.update(visual_cx, |pane, cx| {
        pane.toggle_diff_footer(SharedString::from("turn-footer-1"), cx);
    });

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));

    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("diff-file-row:turn-footer-1-file-0")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("diff-file-row:turn-footer-1-file-19")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("diff-file-row:turn-footer-1-file-20")
            .is_none()
    );

    click_debug(visual_cx, "diff-show-more:turn-footer-1");

    assert!(
        visual_cx
            .debug_bounds("diff-show-more:turn-footer-1")
            .is_none()
    );
    assert!(
        visual_cx
            .debug_bounds("diff-file-row:turn-footer-1-file-24")
            .is_some()
    );
}

#[gpui::test]
fn chat_view_turn_diff_rows_expose_hover_open_and_reveal_actions(cx: &mut TestAppContext) {
    use nmd_ui::init as init_ui;

    cx.update(|cx| {
        init_ui(cx, WindowAppearance::Light);
        nmd_i18n::UiLocale::init(cx, ResolvedLocale::En);
    });

    let chat_id = ChatId::from("chat-diff-row-actions");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "Workspace",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let opened_files: Arc<Mutex<Vec<SharedString>>> = Arc::new(Mutex::new(Vec::new()));
    let revealed_files: Arc<Mutex<Vec<SharedString>>> = Arc::new(Mutex::new(Vec::new()));
    let opened_sub = Arc::clone(&opened_files);
    let revealed_sub = Arc::clone(&revealed_files);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event, _cx| match event {
            ChatViewEvent::OpenFile(path) => opened_sub.lock().push(path.clone()),
            ChatViewEvent::RevealFile(path) => revealed_sub.lock().push(path.clone()),
            _ => {}
        })
        .detach();
    });

    let diffs = vec![
        ToolDiff {
            path: "src/app.rs".to_string(),
            old_text: Some("fn a() {}\n".to_string()),
            new_text: "fn a() -> usize { 1 }\n".to_string(),
            change_type: Some(ToolDiffChangeType::Edited),
            truncated: None,
            precomputed: None,
        },
        ToolDiff {
            path: "src/old.rs".to_string(),
            old_text: Some("fn legacy() {}\n".to_string()),
            new_text: String::new(),
            change_type: Some(ToolDiffChangeType::Deleted),
            truncated: None,
            precomputed: None,
        },
    ];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                items: vec![
                    user_item("u1", 1, "Update app and delete old", 1_000),
                    tool_item(
                        "t1",
                        1,
                        ToolCallType::Edit,
                        ToolCallStatus::Completed,
                        "Edit files",
                        Some(diffs),
                        2_000,
                    ),
                    assistant_item("a1", 1, "Done.", false, 3_000),
                    turn_status_item("s1", 1, TurnOutcome::Completed, 4_000),
                ],
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 4,
                    total_items: 4,
                },
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    pane.update(visual_cx, |pane, cx| {
        pane.toggle_diff_footer(SharedString::from("turn-footer-1"), cx);
    });

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));

    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    let open_edited = visual_cx
        .debug_bounds("diff-row-open:turn-footer-1-file-0")
        .expect("edited file open button");

    let reveal_edited = visual_cx
        .debug_bounds("diff-row-reveal:turn-footer-1-file-0")
        .expect("edited file reveal button");

    assert!(
        visual_cx
            .debug_bounds("diff-row-open:turn-footer-1-file-1")
            .is_none(),
        "deleted file must hide open file action"
    );

    let reveal_deleted = visual_cx
        .debug_bounds("diff-row-reveal:turn-footer-1-file-1")
        .expect("deleted file reveal button");

    visual_cx.simulate_click(open_edited.center(), Modifiers::none());
    visual_cx.simulate_click(reveal_edited.center(), Modifiers::none());
    visual_cx.simulate_click(reveal_deleted.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(*opened_files.lock(), vec![SharedString::from("src/app.rs")]);
    assert_eq!(
        *revealed_files.lock(),
        vec![
            SharedString::from("src/app.rs"),
            SharedString::from("src/old.rs"),
        ]
    );

    assert!(
        visual_cx
            .debug_bounds("diff-file-deleted:turn-footer-1-file-0")
            .is_none(),
        "edited file must not use deleted styling"
    );
    assert!(
        visual_cx
            .debug_bounds("diff-file-deleted:turn-footer-1-file-1")
            .is_some(),
        "deleted file must render with deleted styling"
    );

    assert!(
        visual_cx
            .debug_bounds("diff-file-reveal:turn-footer-1-file-0")
            .is_none(),
        "clicking quick actions must not expand the file row"
    );
}

#[test]
fn split_display_file_path_strips_workspace_root_and_separates_dir() {
    use nmd_base::path::split_display_file_path;

    let (base, dir) = split_display_file_path("crates/chat_ui/src/diff_summary.rs", None);

    assert_eq!(base, "diff_summary.rs");
    assert_eq!(dir.as_deref(), Some("crates/chat_ui/src"));

    let (root_base, root_dir) = split_display_file_path("Cargo.toml", None);

    assert_eq!(root_base, "Cargo.toml");
    assert_eq!(root_dir, None);

    let (win_base, win_dir) = split_display_file_path(
        "C:\\Projects\\Demo\\crates\\app\\src\\main.rs",
        Some("c:\\projects\\demo\\"),
    );

    assert_eq!(win_base, "main.rs");
    assert_eq!(win_dir.as_deref(), Some("crates/app/src"));

    let (dot_base, dot_dir) = split_display_file_path("./docs/readme.md", None);

    assert_eq!(dot_base, "readme.md");
    assert_eq!(dot_dir.as_deref(), Some("docs"));
}

#[gpui::test]
async fn lightbox_open_source_file_button_and_controls_hint_render_and_emit(
    cx: &mut TestAppContext,
) {
    use std::path::PathBuf;

    use nmd_chat_ui::{
        ImageByteLoader, ImageGalleryItem, ImageLightboxEvent, ImageLightboxRequest,
        ImageLightboxView, ImageSourceRef, LightboxPayload, LoadedImageBytes,
    };

    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    init_chat_ui_test(cx);

    let expected_path = PathBuf::from("/tmp/sample-preview.png");
    let loader_path = expected_path.clone();

    let loader: ImageByteLoader = Arc::new(move |_source| {
        Ok(LoadedImageBytes {
            bytes: TINY_PNG.to_vec(),
            media_type: Some("image/png".to_string()),
            reveal_path: Some(loader_path.clone()),
            file_stamp: None,
        })
    });

    let (lightbox, visual_cx) =
        cx.add_window_view(|_window, cx| ImageLightboxView::new(Some(loader), cx));

    let opened_paths = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
    let revealed_paths = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
    let opened_sink = Arc::clone(&opened_paths);
    let revealed_sink = Arc::clone(&revealed_paths);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&lightbox, move |_lb, event, _cx| match event {
            ImageLightboxEvent::OpenFile(path) => opened_sink.lock().push(path.clone()),
            ImageLightboxEvent::RevealFile(path) => revealed_sink.lock().push(path.clone()),
            _ => {}
        })
        .detach();
    });

    lightbox.update(visual_cx, |lb, cx| {
        lb.open_payload(
            LightboxPayload::Images(ImageLightboxRequest {
                images: vec![ImageGalleryItem::from_source(
                    ImageSourceRef::LocalFile {
                        path: SharedString::from("/tmp/sample-preview.png"),
                    },
                    Some(SharedString::from("sample-preview.png")),
                )],
                initial_index: 0,
            }),
            cx,
        );
    });

    for _ in 0..40 {
        visual_cx.run_until_parked();

        if lightbox.read_with(visual_cx, |lb, _| lb.is_ready()) {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;
    }

    visual_cx.run_until_parked();

    assert!(
        lightbox.read_with(visual_cx, |lb, _| lb.is_ready()),
        "lightbox must decode local image"
    );
    assert!(
        visual_cx.debug_bounds("lightbox-controls-hint").is_some(),
        "lightbox must render bottom keyboard hint bar"
    );

    let open_bounds = visual_cx
        .debug_bounds("lightbox-open-file")
        .expect("open source file button");

    let reveal_bounds = visual_cx
        .debug_bounds("lightbox-reveal-file")
        .expect("reveal source file button");

    visual_cx.simulate_click(open_bounds.center(), Modifiers::none());
    visual_cx.simulate_click(reveal_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(*opened_paths.lock(), vec![expected_path.clone()]);
    assert_eq!(*revealed_paths.lock(), vec![expected_path]);

    // Data URI images without a backing file must hide source-file actions while keeping the hint bar.
    lightbox.update(visual_cx, |lb, cx| {
        lb.open_payload(
            LightboxPayload::Images(ImageLightboxRequest {
                images: vec![ImageGalleryItem::from_source(
                    ImageSourceRef::data_uri(
                        "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNgAAIAAAUAAQ2p9AAAAABJRU5ErkJggg==",
                    ),
                    Some(SharedString::from("inline.png")),
                )],
                initial_index: 0,
            }),
            cx,
        );
    });

    for _ in 0..40 {
        visual_cx.run_until_parked();

        if lightbox.read_with(visual_cx, |lb, _| lb.is_ready()) {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;
    }

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("lightbox-open-file").is_none(),
        "data URI image must not show open source file button"
    );
    assert!(
        visual_cx.debug_bounds("lightbox-controls-hint").is_some(),
        "data URI image must still render bottom hint bar"
    );
}

#[gpui::test]
async fn work_group_read_and_image_view_tools_render_local_image_fallback_previews(
    cx: &mut TestAppContext,
) {
    use nmd_base::id::BlobId;
    use nmd_chat_ui::{
        ImageByteLoader, ImageLightboxRequest, ImageSourceRef, LoadedImageBytes, clear_image_cache,
    };
    use nmd_protocol::chat::BlobRef;

    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    cx.update(|cx| {
        nmd_ui::init(cx, WindowAppearance::Light);
        nmd_i18n::UiLocale::init(cx, ResolvedLocale::En);
        clear_image_cache(cx);
    });

    let chat_id = ChatId::from("chat-read-local-img");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let loader: ImageByteLoader = Arc::new(|_source| {
        Ok(LoadedImageBytes {
            bytes: TINY_PNG.to_vec(),
            media_type: Some("image/png".to_string()),
            reveal_path: None,
            file_stamp: None,
        })
    });

    let lightbox_requests = Arc::new(Mutex::new(Vec::<ImageLightboxRequest>::new()));
    let lightbox_sink = Arc::clone(&lightbox_requests);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event, _cx| {
            if let ChatViewEvent::OpenImageLightbox(req) = event {
                lightbox_sink.lock().push(req.clone());
            }
        })
        .detach();
    });

    let items = vec![
        user_item("u1", 1, "Inspect diagram", 1_000),
        TranscriptItem::ToolCall(Box::new(ToolCallItem {
            id: TranscriptItemId::from("t-read"),
            turn: 1,
            tool_call_id: ToolCallId::from("call-read"),
            name: "Read".to_string(),
            title: "Read files".to_string(),
            tool_type: ToolCallType::Read,
            status: ToolCallStatus::Completed,
            input_text: None,
            output_text: None,
            exit_code: None,
            locations: vec![
                ToolLocation {
                    path: "docs/diagram.png".to_string(),
                    line: None,
                },
                ToolLocation {
                    path: "src/lib.rs".to_string(),
                    line: None,
                },
            ],
            diffs: None,
            images: None,
            html_render: None,
            created_at_ms: 1_500,
        })),
        TranscriptItem::ToolCall(Box::new(ToolCallItem {
            id: TranscriptItemId::from("t-read-failed"),
            turn: 1,
            tool_call_id: ToolCallId::from("call-read-failed"),
            name: "Read".to_string(),
            title: "Read missing image".to_string(),
            tool_type: ToolCallType::Read,
            status: ToolCallStatus::Failed,
            input_text: None,
            output_text: None,
            exit_code: None,
            locations: vec![ToolLocation {
                path: "docs/missing.png".to_string(),
                line: None,
            }],
            diffs: None,
            images: None,
            html_render: None,
            created_at_ms: 1_600,
        })),
        TranscriptItem::ToolCall(Box::new(ToolCallItem {
            id: TranscriptItemId::from("t-view-img"),
            turn: 1,
            tool_call_id: ToolCallId::from("call-view-img"),
            name: "view_image".to_string(),
            title: "View mockup".to_string(),
            tool_type: ToolCallType::Other,
            status: ToolCallStatus::Completed,
            input_text: None,
            output_text: None,
            exit_code: None,
            locations: vec![ToolLocation {
                path: "assets/mockup.webp".to_string(),
                line: None,
            }],
            diffs: None,
            images: None,
            html_render: None,
            created_at_ms: 1_700,
        })),
        TranscriptItem::ToolCall(Box::new(ToolCallItem {
            id: TranscriptItemId::from("t-view-blob"),
            turn: 1,
            tool_call_id: ToolCallId::from("call-view-blob"),
            name: "view_image".to_string(),
            title: "View inline blob".to_string(),
            tool_type: ToolCallType::Other,
            status: ToolCallStatus::Completed,
            input_text: None,
            output_text: None,
            exit_code: None,
            locations: vec![ToolLocation {
                path: "assets/ignored.png".to_string(),
                line: None,
            }],
            diffs: None,
            images: Some(vec![BlobRef {
                blob_id: BlobId::from("blob-inline-1"),
                media_type: "image/png".to_string(),
                byte_length: TINY_PNG.len() as u64,
            }]),
            html_render: None,
            created_at_ms: 1_800,
        })),
        assistant_item("a1", 1, "Reviewed.", false, 2_000),
        turn_status_item("s1", 1, TurnOutcome::Completed, 2_100),
    ];

    let total_items = items.len();

    pane.update(visual_cx, |pane, cx| {
        pane.set_image_loader(loader);
        pane.set_workspace_root(Some(SharedString::from("/repo")));

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: total_items,
                    total_items,
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let (work_key, sg_ids, read_ids, gen_ids, blob_step_has_local) =
        pane.read_with(visual_cx, |pane, _| {
            pane.rows()
                .iter()
                .find_map(|row| match row.as_ref() {
                    PreparedRow::WorkGroup(wg) => {
                        let sgs: Vec<SharedString> =
                            wg.semantic_groups.iter().map(|g| g.id.clone()).collect();

                        let mut reads = Vec::new();
                        let mut gens = Vec::new();
                        let mut blob_has_local = false;

                        for step in wg.semantic_groups.iter().flat_map(|g| g.steps.iter()) {
                            match step {
                                WorkStep::Read { id, .. } => reads.push(id.clone()),
                                WorkStep::GenericTool {
                                    id,
                                    images,
                                    local_image_paths,
                                    ..
                                } => {
                                    if !images.is_empty() {
                                        blob_has_local = !local_image_paths.is_empty();
                                    } else if !local_image_paths.is_empty() {
                                        gens.push(id.clone());
                                    }
                                }
                                _ => {}
                            }
                        }

                        Some((wg.key.clone(), sgs, reads, gens, blob_has_local))
                    }
                    _ => None,
                })
                .expect("work group row")
        });

    assert!(
        !blob_step_has_local,
        "tools with inline blobs must not duplicate local image paths"
    );
    assert_eq!(read_ids.len(), 3);
    assert_eq!(gen_ids.len(), 1);

    pane.update(visual_cx, |pane, cx| {
        pane.toggle_work_group(work_key, cx);

        for sg in sg_ids {
            pane.toggle_semantic_group(sg, cx);
        }

        for step_id in &gen_ids {
            pane.toggle_tool_step(step_id.clone(), cx);
        }
    });

    for _ in 0..20 {
        visual_cx.run_until_parked();

        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(40));

        visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    }

    visual_cx.run_until_parked();

    assert_eq!(read_ids[0].as_ref(), "work-1-t-read-tool-t-read-read-0");
    assert_eq!(read_ids[1].as_ref(), "work-1-t-read-tool-t-read-read-1");
    assert_eq!(
        read_ids[2].as_ref(),
        "work-1-t-read-tool-t-read-failed-read-0"
    );
    assert_eq!(gen_ids[0].as_ref(), "work-1-t-read-tool-t-view-img");

    let read_thumb = visual_cx
        .debug_bounds("work-1-t-read-tool-t-read-read-0-local-img-0")
        .expect("Read local image thumbnail must render");

    assert!(
        visual_cx
            .debug_bounds("work-1-t-read-tool-t-read-read-1-local-img-0")
            .is_none(),
        "non-image Read file must not render image thumbnail"
    );
    assert!(
        visual_cx
            .debug_bounds("work-1-t-read-tool-t-read-failed-read-0-local-img-0")
            .is_none(),
        "failed Read image must not render image thumbnail"
    );

    let view_img_thumb = visual_cx
        .debug_bounds("work-1-t-read-tool-t-view-img-gen-img-0")
        .expect("view_image local fallback thumbnail must render");

    visual_cx.simulate_click(read_thumb.center(), Modifiers::none());
    visual_cx.simulate_click(view_img_thumb.center(), Modifiers::none());
    visual_cx.run_until_parked();

    let requests = lightbox_requests.lock().clone();

    assert_eq!(requests.len(), 2);

    match &requests[0].images[0].source {
        ImageSourceRef::LocalFile { path } => {
            assert!(path.ends_with("diagram.png"), "unexpected path: {path}");
        }
        other => panic!("expected local file source, got {other:?}"),
    }

    match &requests[1].images[0].source {
        ImageSourceRef::LocalFile { path } => {
            assert!(path.ends_with("mockup.webp"), "unexpected path: {path}");
        }
        other => panic!("expected local file source, got {other:?}"),
    }
}

#[gpui::test]
async fn link_menu_exposes_preview_image_only_for_local_image_links(cx: &mut TestAppContext) {
    use nmd_chat_ui::{ImageLightboxRequest, ImageSourceRef};

    let (chat_id, pane, visual_cx) = mount_chat_view(cx, "chat-link-preview-image", "NiuMaDev");

    let lightbox_requests = Arc::new(Mutex::new(Vec::<ImageLightboxRequest>::new()));
    let lightbox_sink = Arc::clone(&lightbox_requests);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event, _cx| {
            if let ChatViewEvent::OpenImageLightbox(req) = event {
                lightbox_sink.lock().push(req.clone());
            }
        })
        .detach();
    });

    let markdown = "Check [Diagram](./docs/arch.png), [Source](src/main.rs), and [Remote](https://example.com/pic.png).";

    pane.update(visual_cx, |pane, cx| {
        pane.set_workspace_root(Some(SharedString::from("/repo")));

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    user_item("u1", 1, "Show links", 1_000),
                    assistant_item("a1", 1, markdown, false, 1_500),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let img_link_bounds = pane
        .read_with(visual_cx, |pane, _| pane.link_bounds("./docs/arch.png"))
        .expect("local image link bounds");

    visual_cx.simulate_click(img_link_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("transcript-link-menu").is_some());

    click_debug(visual_cx, "link-menu-preview-image");

    assert!(
        visual_cx.debug_bounds("transcript-link-menu").is_none(),
        "clicking Preview image must dismiss link menu"
    );

    let requests = lightbox_requests.lock().clone();

    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].images[0].source,
        ImageSourceRef::LocalFile {
            path: SharedString::from("/repo/docs/arch.png"),
        }
    );

    // Non-image local file links must not expose Preview image.
    let code_link_bounds = pane
        .read_with(visual_cx, |pane, _| pane.link_bounds("src/main.rs"))
        .expect("code file link bounds");

    visual_cx.simulate_click(code_link_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("transcript-link-menu").is_some());
    assert!(
        visual_cx.debug_bounds("link-menu-preview-image").is_none(),
        "non-image file link must hide Preview image item"
    );

    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("transcript-link-menu").is_none());

    // External URL links ending with an image extension must not expose local Preview image.
    let ext_link_bounds = pane
        .read_with(visual_cx, |pane, _| {
            pane.link_bounds("https://example.com/pic.png")
        })
        .expect("external image URL link bounds");

    visual_cx.simulate_click(ext_link_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("transcript-link-menu").is_some());
    assert!(
        visual_cx.debug_bounds("link-menu-preview-image").is_none(),
        "external URL link must hide local Preview image item"
    );
}

#[gpui::test]
async fn right_clicking_transcript_links_opens_and_switches_link_menu(cx: &mut TestAppContext) {
    use gpui::MouseButton;

    let (chat_id, pane, visual_cx) = mount_chat_view(cx, "chat-right-click-links", "NiuMaDev");

    let markdown = "Inspect plain text here.\n\nOpen [Diagram](./docs/arch.png) or visit [Zed](https://zed.dev).";

    pane.update(visual_cx, |pane, cx| {
        pane.set_workspace_root(Some(SharedString::from("/repo")));

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    user_item("u1", 1, "Show links", 1_000),
                    assistant_item("a1", 1, markdown, false, 1_500),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let local_link_bounds = pane
        .read_with(visual_cx, |pane, _| pane.link_bounds("./docs/arch.png"))
        .expect("local link bounds");

    let ext_link_bounds = pane
        .read_with(visual_cx, |pane, _| pane.link_bounds("https://zed.dev"))
        .expect("external link bounds");

    // 1. Right-click local image link opens LinkMenu with local actions.
    visual_cx.simulate_mouse_down(
        local_link_bounds.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_up(
        local_link_bounds.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("transcript-link-menu").is_some());
    assert!(visual_cx.debug_bounds("link-menu-open-file").is_some());
    assert!(visual_cx.debug_bounds("link-menu-preview-image").is_some());

    // 2. Right-clicking a second link while the first menu is open switches directly to it.
    visual_cx.simulate_mouse_down(
        ext_link_bounds.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_up(
        ext_link_bounds.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("transcript-link-menu").is_some());
    assert!(visual_cx.debug_bounds("link-menu-open-external").is_some());
    assert!(visual_cx.debug_bounds("link-menu-copy-url").is_some());

    // 3. Right-clicking outside links dismisses the open LinkMenu.
    let empty_pos = point(px(12.0), px(12.0));

    visual_cx.simulate_mouse_down(empty_pos, MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(empty_pos, MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("transcript-link-menu").is_none());

    // 4. Right-clicking an active text selection keeps the selection, hides the horizontal
    // floating bar, and opens the vertical selection context menu at the cursor.
    let copied_events = Arc::new(Mutex::new(Vec::<String>::new()));
    let copied_sink = Arc::clone(&copied_events);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event, _cx| {
            if let ChatViewEvent::CopyText(text) = event {
                copied_sink.lock().push(text.to_string());
            }
        })
        .detach();
    });

    let plain_bounds = pane
        .read_with(visual_cx, |pane, _| pane.segment_bounds(1, 0))
        .expect("plain text bounds");

    let drag_start = point(plain_bounds.left() + px(4.0), plain_bounds.center().y);
    let drag_end = point(plain_bounds.right() - px(4.0), plain_bounds.center().y);

    visual_cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("transcript-selection-menu")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("transcript-selection-context-menu")
            .is_none()
    );

    let selected_before = pane.read_with(visual_cx, |pane, _| pane.selected_text());

    assert!(!selected_before.trim().is_empty());

    let selected_pos = point(plain_bounds.left() + px(36.0), plain_bounds.center().y);

    visual_cx.simulate_mouse_down(selected_pos, MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(selected_pos, MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |pane, _| pane.selected_text()),
        selected_before
    );
    assert!(
        visual_cx
            .debug_bounds("transcript-selection-menu")
            .is_none(),
        "horizontal floating toolbar must hide while right-click selection context menu is open"
    );
    assert!(
        visual_cx
            .debug_bounds("transcript-selection-context-menu")
            .is_some()
    );
    assert!(visual_cx.debug_bounds("selection-context-copy").is_some());
    assert!(visual_cx.debug_bounds("selection-context-quote").is_some());

    // 5. Right-clicking a second spot inside the same selection keeps the context menu open.
    let second_pos = point(plain_bounds.left() + px(16.0), plain_bounds.center().y);

    visual_cx.simulate_mouse_down(second_pos, MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(second_pos, MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("transcript-selection-context-menu")
            .is_some()
    );

    // 6. Clicking Copy in the selection context menu emits CopyText and dismisses the menu.
    let copy_bounds = visual_cx
        .debug_bounds("selection-context-copy")
        .expect("selection context copy bounds");

    visual_cx.simulate_mouse_down(copy_bounds.center(), MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(copy_bounds.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("transcript-selection-context-menu")
            .is_none()
    );
    assert_eq!(copied_events.lock().as_slice(), &[selected_before]);

    // 7. Right-clicking unselected plain text opens neither LinkMenu nor selection ContextMenu.
    visual_cx.simulate_mouse_down(empty_pos, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(empty_pos, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx.simulate_mouse_down(selected_pos, MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(selected_pos, MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("transcript-link-menu").is_none());
    assert!(
        visual_cx
            .debug_bounds("transcript-selection-context-menu")
            .is_none()
    );
}

#[gpui::test]
async fn streaming_work_group_hides_live_tool_preview_until_expanded(cx: &mut TestAppContext) {
    let (chat_id, pane, visual_cx) =
        mount_chat_view(cx, "chat-streaming-work-group-collapsed", "NiuMaDev");

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 3,
                    total_items: 3,
                },
                items: vec![
                    user_item(
                        "u1",
                        1,
                        "Inspect settings provider buttons",
                        1_750_000_000_000,
                    ),
                    thought_item(
                        "th1",
                        1,
                        "Checking StatefulInteractiveElement imports",
                        true,
                        1_750_000_001_000,
                    ),
                    tool_item(
                        "t1",
                        1,
                        ToolCallType::Execute,
                        ToolCallStatus::InProgress,
                        "rg -n compact_row_icon_button crates/app/src",
                        None,
                        1_750_000_002_000,
                    ),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Prompting,
                    title: "Streaming WorkGroup".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let work_key = pane.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::WorkGroup(wg) => {
                    assert!(wg.streaming, "work group must be streaming");
                    assert_eq!(
                        wg.focus_label.as_ref(),
                        "Checking StatefulInteractiveElement imports"
                    );

                    Some(wg.key.clone())
                }
                _ => None,
            })
            .expect("streaming work group row")
    });

    let root_selector: &'static str =
        Box::leak(format!("work-group-root:{work_key}").into_boxed_str());

    let header_selector: &'static str =
        Box::leak(format!("work-group-header:{work_key}").into_boxed_str());

    let reveal_selector: &'static str =
        Box::leak(format!("work-group-reveal:{work_key}").into_boxed_str());

    let root_bounds = visual_cx
        .debug_bounds(root_selector)
        .expect("collapsed streaming work group root bounds");

    let header_bounds = visual_cx
        .debug_bounds(header_selector)
        .expect("collapsed streaming work group header bounds");

    assert!(
        visual_cx.debug_bounds(reveal_selector).is_none(),
        "collapsed streaming work group must not mount detail subtree"
    );
    assert!(
        (f32::from(root_bounds.size.height) - f32::from(header_bounds.size.height)).abs() < 0.5,
        "collapsed streaming work group must render only the header without a live preview sub-item (root={}, header={})",
        f32::from(root_bounds.size.height),
        f32::from(header_bounds.size.height),
    );

    // Expanding the streaming work group reveals its detail tree.
    pane.update(visual_cx, |pane, cx| {
        pane.toggle_work_group(work_key.clone(), cx);
    });

    visual_cx.run_until_parked();

    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();
    }

    let reveal_bounds = visual_cx
        .debug_bounds(reveal_selector)
        .expect("expanded streaming work group reveal bounds");

    assert!(
        f32::from(reveal_bounds.size.height) > 10.0,
        "expanding streaming work group must reveal tool call details"
    );
}

#[gpui::test]
async fn scroll_to_bottom_button_hides_at_bottom_across_scroll_click_and_scrollbar_drag(
    cx: &mut TestAppContext,
) {
    use gpui::MouseButton;

    let (chat_id, pane, visual_cx) = mount_chat_view(cx, "chat-scroll-to-bottom-sync", "NiuMaDev");

    let mut items = Vec::new();

    for turn in 1..=25u32 {
        items.push(user_item(
            &format!("u-{turn}"),
            turn,
            "Long conversation prompt to make the transcript scrollable",
            u64::from(turn) * 1000,
        ));

        items.push(assistant_item(
            &format!("a-{turn}"),
            turn,
            "Assistant response with enough vertical content to exceed one viewport.",
            false,
            u64::from(turn) * 1000 + 500,
        ));
    }

    let total_items = items.len();

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: total_items,
                    total_items,
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Scroll Sync".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(
        !pane.read_with(visual_cx, |pane, _| pane.show_scroll_to_bottom()),
        "initial tail-following view must hide jump-to-bottom button"
    );

    // 1. Scrolling up shows the button; scrolling back into the bottom padding hides it.
    visual_cx.simulate_event(ScrollEvent {
        position: point(px(200.0), px(200.0)),
        delta: ScrollDelta::Pixels(point(px(0.0), px(240.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();

    assert!(pane.read_with(visual_cx, |pane, _| pane.show_scroll_to_bottom()));

    // Scroll down to within 10px of the bottom (inside bottom padding).
    visual_cx.simulate_event(ScrollEvent {
        position: point(px(200.0), px(200.0)),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-230.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();

    assert!(
        !pane.read_with(visual_cx, |pane, _| pane.show_scroll_to_bottom()),
        "button must hide once the viewport is within the bottom padding"
    );

    // 2. Smooth scroll_to_bottom keeps the button hidden throughout the animation and on arrival.
    visual_cx.simulate_event(ScrollEvent {
        position: point(px(200.0), px(200.0)),
        delta: ScrollDelta::Pixels(point(px(0.0), px(360.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();

    assert!(pane.read_with(visual_cx, |pane, _| pane.show_scroll_to_bottom()));

    pane.update(visual_cx, |pane, cx| {
        pane.scroll_to_bottom(cx);
    });

    for _ in 0..20 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(25));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();

        assert!(
            !pane.read_with(visual_cx, |pane, _| pane.show_scroll_to_bottom()),
            "smooth scroll_to_bottom must not flash or strand the button"
        );
    }

    // 3. Programmatic scroll_by_wheel back to bottom (which bypasses scroll_handler) hides button.
    visual_cx.simulate_event(ScrollEvent {
        position: point(px(200.0), px(200.0)),
        delta: ScrollDelta::Pixels(point(px(0.0), px(200.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();

    assert!(pane.read_with(visual_cx, |pane, _| pane.show_scroll_to_bottom()));

    pane.update(visual_cx, |pane, cx| {
        pane.scroll_by_wheel(ScrollDelta::Pixels(point(px(0.0), px(-300.0))), cx);
    });

    visual_cx.run_until_parked();

    assert!(
        !pane.read_with(visual_cx, |pane, _| pane.show_scroll_to_bottom()),
        "returning to bottom via scroll_by_wheel must hide the button after layout"
    );

    // 4. Clicking the bottom of the scrollbar track after scrolling up must also hide the button.
    visual_cx.simulate_event(ScrollEvent {
        position: point(px(200.0), px(200.0)),
        delta: ScrollDelta::Pixels(point(px(0.0), px(300.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();

    assert!(pane.read_with(visual_cx, |pane, _| pane.show_scroll_to_bottom()));

    let viewport = visual_cx.update(|window, _| window.viewport_size());
    let track_bottom = point(viewport.width - px(5.0), viewport.height - px(8.0));

    visual_cx.simulate_mouse_down(track_bottom, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(track_bottom, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        !pane.read_with(visual_cx, |pane, _| pane.show_scroll_to_bottom()),
        "dragging or clicking the scrollbar to the bottom must hide the button"
    );
}

#[gpui::test]
async fn chat_view_optimistic_ready_chat_transitions_to_prompting_and_rolls_back(
    cx: &mut TestAppContext,
) {
    let (chat_id, pane, visual_cx) = mount_chat_view(cx, "chat-optimistic-ready", "NiuMaDev");

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 2,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    user_item("u1", 1, "First message", 1_750_000_000_000),
                    assistant_item("a1", 1, "First reply", false, 1_750_000_001_000),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    let optimistic_id = pane.update(visual_cx, |pane, cx| {
        pane.push_optimistic_user_message("Second message".to_string(), None, cx)
    });

    pane.read_with(visual_cx, |pane, _| {
        assert_eq!(pane.slots().phase, ChatPhase::Prompting);

        let user_texts: Vec<&str> = pane
            .rows()
            .iter()
            .filter_map(|row| match row.as_ref() {
                PreparedRow::UserMessage(user) => Some(user.text.as_ref()),
                _ => None,
            })
            .collect();

        assert_eq!(user_texts, vec!["First message", "Second message"]);
    });

    pane.update(visual_cx, |pane, cx| {
        pane.rollback_optimistic_user_message(&optimistic_id, cx);
    });

    pane.read_with(visual_cx, |pane, _| {
        assert_eq!(pane.slots().phase, ChatPhase::Ready);

        let user_texts: Vec<&str> = pane
            .rows()
            .iter()
            .filter_map(|row| match row.as_ref() {
                PreparedRow::UserMessage(user) => Some(user.text.as_ref()),
                _ => None,
            })
            .collect();

        assert_eq!(user_texts, vec!["First message"]);
    });

    // Re-push optimistic prompt and confirm the runtime UserMessage flushes immediately
    // even when the slot is already in Prompting and frame pacing would otherwise defer updates.
    pane.update(visual_cx, |pane, cx| {
        pane.push_optimistic_user_message("Third message".to_string(), None, cx);

        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 2,
                to_revision: 3,
                ops: vec![
                    ViewOp::SpliceItems {
                        from_index: 2,
                        delete_count: 0,
                        items: vec![user_item("u2", 2, "Third message", 1_750_000_002_000)],
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Phase(ChatPhase::Prompting),
                    },
                ],
            }],
            cx,
        );
    });

    pane.read_with(visual_cx, |pane, _| {
        assert_eq!(pane.slots().phase, ChatPhase::Prompting);

        let user_rows: Vec<(&str, &str)> = pane
            .rows()
            .iter()
            .filter_map(|row| match row.as_ref() {
                PreparedRow::UserMessage(user) => Some((user.item_id.as_str(), user.text.as_ref())),
                _ => None,
            })
            .collect();

        assert_eq!(
            user_rows,
            vec![("u1", "First message"), ("u2", "Third message")]
        );
    });
}

#[gpui::test]
fn discarding_queued_answer_restores_question_button_without_other_patches(
    cx: &mut TestAppContext,
) {
    use nmd_protocol::chat::{AsyncQuestionAttachment, QueuedPromptItem};

    let (chat_id, pane, visual) = mount_chat_view(cx, "chat-queued-answer", "NiuMaDev");

    let mut question = assistant_item("q", 1, "Pick one", false, 1000);

    let TranscriptItem::AssistantMessage(message) = &mut question else {
        unreachable!();
    };

    message.async_questions = Some(AsyncQuestionAttachment {
        message_id: "q".into(),
        questions: Vec::new(),
    });

    let answer = QueuedPromptItem {
        id: "queued".into(),
        text: "Reply".into(),
        async_question_message_id: Some("q".into()),
        attachments: Vec::new(),
        references: None,
        created_at_ms: 1100,
        editing: None,
    };

    pane.update(visual, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 1,
                    total_items: 1,
                },
                items: vec![question],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    queued_prompts: Some(vec![answer]),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual.run_until_parked();

    assert!(visual.debug_bounds("reopen-async-question-btn:q").is_none());

    pane.update(visual, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 1,
                to_revision: 2,
                ops: vec![ViewOp::ReplaceSlot {
                    slot: ViewSlotPatch::QueuedPrompts(Vec::new()),
                }],
            }],
            cx,
        );
    });

    visual.run_until_parked();

    assert!(visual.debug_bounds("reopen-async-question-btn:q").is_some());

    // Discarding a queued answer while the window is hidden must also flush on visibility restore.
    pane.update(visual, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 2,
                to_revision: 3,
                ops: vec![ViewOp::ReplaceSlot {
                    slot: ViewSlotPatch::QueuedPrompts(vec![QueuedPromptItem {
                        id: "queued-2".into(),
                        text: "Reply".into(),
                        async_question_message_id: Some("q".into()),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 1200,
                        editing: None,
                    }]),
                }],
            }],
            cx,
        );
    });

    visual.run_until_parked();

    assert!(visual.debug_bounds("reopen-async-question-btn:q").is_none());

    pane.update(visual, |pane, cx| {
        pane.set_window_visible(false, cx);

        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id,
                from_revision: 3,
                to_revision: 4,
                ops: vec![ViewOp::ReplaceSlot {
                    slot: ViewSlotPatch::QueuedPrompts(Vec::new()),
                }],
            }],
            cx,
        );

        pane.set_window_visible(true, cx);
    });

    visual.run_until_parked();

    assert!(visual.debug_bounds("reopen-async-question-btn:q").is_some());
}

#[gpui::test]
async fn question_answer_card_wraps_long_text_and_folds_optional_freeform(cx: &mut TestAppContext) {
    let (chat_id, pane, visual_cx) = mount_chat_view(cx, "chat-question-answer-card", "NiuMaDev");

    let long_q1 = "独立的 gpui 仓库不再包含 gpui_tokio（仅约 100 行 Tokio 桥接代码），希望如何处理 gpui_tokio 以及工作区依赖路径和 CI 缓存配置？";
    let long_q2 = "NiuMaDev 的 3 个 GitHub Actions workflow（ci / macos-package / windows-package）目前写死了检测 ../zed/ 并检出 f32y/zed，是否一并切换到新仓库并同步更新构建脚本？";
    let long_a1 = "保留 third_party/gpui_tokio 并在 workspace Cargo.toml 中显式指向独立 gpui 仓库的 nmd 分支，确保离线构建和 CI 均保持稳定";

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    user_item("u1", 1, "Update gpui fork", 1_750_000_000_000),
                    TranscriptItem::QuestionAnswer(Box::new(QuestionAnswerItem {
                        id: TranscriptItemId::from("qa-1"),
                        turn: 1,
                        request_type: QuestionAnswerRequestType::Form,
                        title: Some("The agent has 2 questions.".to_string()),
                        entries: vec![
                            QuestionAnswerReceiptEntry {
                                question: long_q1.to_string(),
                                answer: long_a1.to_string(),
                                skipped: None,
                            },
                            QuestionAnswerReceiptEntry {
                                question: format!("Optional free-form answer to: {long_q1}"),
                                answer: String::new(),
                                skipped: Some(true),
                            },
                            QuestionAnswerReceiptEntry {
                                question: long_q2.to_string(),
                                answer: "Yes, switch all workflows".to_string(),
                                skipped: None,
                            },
                            QuestionAnswerReceiptEntry {
                                question: format!("Optional free-form answer to: {long_q2}"),
                                answer: "Update release scripts too".to_string(),
                                skipped: None,
                            },
                        ],
                        outcome: QuestionAnswerOutcome::Answered,
                        url: None,
                        display_host: None,
                        elicitation_id: None,
                        completed_at_ms: Some(1_750_000_001_000),
                        created_at_ms: 1_750_000_001_000,
                    })),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Question Receipt".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    pane.read_with(visual_cx, |pane, _| {
        let qa = pane
            .rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::QuestionAnswer(qa) => Some(qa),
                _ => None,
            })
            .expect("QuestionAnswerRow rendered");

        assert_eq!(
            qa.entries.len(),
            2,
            "companion optional free-form fields must fold into their parent questions"
        );
        assert_eq!(qa.entries[0].answer, long_a1);
        assert_eq!(
            qa.entries[1].answer,
            "Yes, switch all workflows, Update release scripts too (write-in)"
        );
    });

    let card = visual_cx
        .debug_bounds("question-answer-card:qa-qa-1")
        .expect("question answer card bounds");

    let header = visual_cx
        .debug_bounds("question-answer-header:qa-qa-1")
        .expect("question answer header bounds");

    let entry0 = visual_cx
        .debug_bounds("question-answer-entry:qa-qa-1:0")
        .expect("first question entry bounds");

    let entry1 = visual_cx
        .debug_bounds("question-answer-entry:qa-qa-1:1")
        .expect("second question entry bounds");

    let q0 = visual_cx
        .debug_bounds("question-answer-q:qa-qa-1:0")
        .expect("first question text bounds");

    let a0 = visual_cx
        .debug_bounds("question-answer-a:qa-qa-1:0")
        .expect("first answer text bounds");

    let q1 = visual_cx
        .debug_bounds("question-answer-q:qa-qa-1:1")
        .expect("second question text bounds");

    let a1 = visual_cx
        .debug_bounds("question-answer-a:qa-qa-1:1")
        .expect("second answer text bounds");

    assert!(
        visual_cx
            .debug_bounds("question-answer-entry:qa-qa-1:2")
            .is_none(),
        "folded companion entries must not render extra rows"
    );

    // Header sits above entry 0, and entry 1 stacks vertically below entry 0.
    assert!(header.bottom() <= entry0.top() + px(1.0));
    assert!(entry0.bottom() <= entry1.top() + px(1.0));

    // Question and answer stack vertically inside each entry and stay strictly inside card bounds.
    assert!(q0.bottom() <= a0.top() + px(1.0));
    assert!(q1.bottom() <= a1.top() + px(1.0));

    for (label, bounds) in [("q0", q0), ("a0", a0), ("q1", q1), ("a1", a1)] {
        assert!(
            bounds.left() >= card.left(),
            "{label} left {:?} must stay inside card left {:?}",
            bounds.left(),
            card.left()
        );
        assert!(
            bounds.right() <= card.right(),
            "{label} right {:?} must not overflow card right {:?}",
            bounds.right(),
            card.right()
        );
    }

    // Long question and answer must wrap across multiple lines inside the card.
    assert!(
        q1.size.height > px(30.0),
        "long question must wrap to multiple lines, got height {:?}",
        q1.size.height
    );
    assert!(
        a0.size.height > px(30.0),
        "long answer must wrap to multiple lines, got height {:?}",
        a0.size.height
    );
}

#[gpui::test]
fn context_compacted_and_interrupted_render_as_unified_dividers_without_breaking_selection(
    cx: &mut TestAppContext,
) {
    use gpui::MouseButton;

    let (chat_id, pane, visual_cx) = mount_chat_view(cx, "chat-dividers", "NiuMaDev");

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 5,
                    total_items: 5,
                },
                items: vec![
                    user_item("u1", 1, "First prompt", 1_000),
                    assistant_item("a1", 1, "Reply before compaction", false, 1_100),
                    TranscriptItem::Notice(Box::new(NoticeItem {
                        id: TranscriptItemId::from("cmp-1"),
                        turn: 1,
                        level: NoticeLevel::Info,
                        notice_type: NoticeType::ContextCompacted,
                        message: "Conversation compacted".to_string(),
                        created_at_ms: 1_200,
                    })),
                    assistant_item("a2", 1, "Reply after compaction", false, 1_300),
                    turn_status_span("ts-1", 1, TurnOutcome::Cancelled, 1_000, 1_400),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let compacted_bounds = visual_cx
        .debug_bounds("context-compacted:notice-cmp-1")
        .expect("context compacted divider bounds");

    let interrupted_bounds = visual_cx
        .debug_bounds("turn-interrupted:turn-interrupted-1")
        .expect("interrupted divider bounds");

    assert!(compacted_bounds.size.width > px(200.0));
    assert!(interrupted_bounds.size.width > px(200.0));
    assert_eq!(compacted_bounds.size.height, interrupted_bounds.size.height);

    // Dragging selection from before the compacted divider to after it must select both replies
    // cleanly without including divider text or misaligning row segment indices.
    let (before_row, after_row) = pane.read_with(visual_cx, |pane, _| {
        let mut before = None;
        let mut after = None;

        for (idx, row) in pane.rows().iter().enumerate() {
            if let PreparedRow::AssistantMarkdown(md) = row.as_ref() {
                let preview = md.preview_text.as_deref().unwrap_or("");

                if preview.contains("Reply before compaction") {
                    before = Some(idx);
                } else if preview.contains("Reply after compaction") {
                    after = Some(idx);
                }
            }
        }

        (
            before.expect("before assistant row"),
            after.expect("after assistant row"),
        )
    });

    let start_bounds = pane
        .read_with(visual_cx, |pane, _| pane.segment_bounds(before_row, 0))
        .expect("before segment bounds");

    let end_bounds = pane
        .read_with(visual_cx, |pane, _| pane.segment_bounds(after_row, 0))
        .expect("after segment bounds");

    let drag_start = point(start_bounds.left() + px(2.0), start_bounds.center().y);
    let drag_end = point(end_bounds.right() - px(2.0), end_bounds.center().y);

    visual_cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let selected = pane.read_with(visual_cx, |pane, _| pane.selected_text());

    assert!(selected.contains("Reply before compaction"));
    assert!(selected.contains("Reply after compaction"));
    assert!(!selected.contains("Conversation compacted"));
}

#[gpui::test]
async fn jump_to_search_hit_resolves_user_assistant_and_notice_rows(cx: &mut TestAppContext) {
    let (chat_id, pane, visual_cx) = mount_chat_view(cx, "chat-search-jump", "NiuMaDev");

    let items = vec![
        user_item("u-1", 1, "Initial question about search", 1_000),
        assistant_item(
            "a-1",
            1,
            "Detailed answer mentioning TestFlight",
            false,
            1_100,
        ),
        TranscriptItem::Notice(Box::new(NoticeItem {
            id: TranscriptItemId::from("n-1"),
            turn: 1,
            level: NoticeLevel::Info,
            notice_type: NoticeType::General,
            message: "Build notice warning".to_string(),
            created_at_ms: 1_200,
        })),
    ];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: items.len(),
                    total_items: items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Search Jump".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    pane.update(visual_cx, |pane, cx| {
        assert!(pane.jump_to_search_hit(&TranscriptItemId::from("u-1"), Some(1), cx));
        assert!(pane.jump_to_search_hit(&TranscriptItemId::from("a-1"), Some(1), cx));
        assert!(pane.jump_to_search_hit(&TranscriptItemId::from("n-1"), Some(1), cx));
        assert!(!pane.jump_to_search_hit(&TranscriptItemId::from("missing-item"), Some(99), cx));
    });
}

#[gpui::test]
async fn chat_find_bar_searches_highlights_toggles_case_and_navigates_matches(
    cx: &mut TestAppContext,
) {
    let (chat_id, pane, visual_cx) = mount_chat_view(cx, "chat-find-bar", "NiuMaDev");

    let items = vec![
        user_item("u-1", 1, "Check TestFlight build", 1_000),
        assistant_item(
            "a-1",
            1,
            "Running `nmd_app --tests` and verifying test output.",
            false,
            1_100,
        ),
        TranscriptItem::Notice(Box::new(NoticeItem {
            id: TranscriptItemId::from("n-1"),
            turn: 1,
            level: NoticeLevel::Info,
            notice_type: NoticeType::General,
            message: "TEST completed".to_string(),
            created_at_ms: 1_200,
        })),
    ];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: items.len(),
                    total_items: items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Find Bar".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    pane.update_in(visual_cx, |pane, window, cx| {
        pane.open_find(window, cx);

        assert!(pane.is_find_open());
    });

    visual_cx.run_until_parked();

    let viewport_sel: &'static str =
        Box::leak(format!("chat-view:{}", chat_id.as_str()).into_boxed_str());

    let find_bar_sel: &'static str =
        Box::leak(format!("chat-find-bar:{}", chat_id.as_str()).into_boxed_str());

    let viewport_bounds = visual_cx
        .debug_bounds(viewport_sel)
        .expect("chat view viewport bounds");

    let find_bounds = visual_cx
        .debug_bounds(find_bar_sel)
        .expect("chat find bar bounds must be laid out when open");

    assert!(
        find_bounds.top() >= viewport_bounds.top()
            && find_bounds.bottom() <= viewport_bounds.bottom()
            && find_bounds.left() >= viewport_bounds.left()
            && find_bounds.right() <= viewport_bounds.right(),
        "FindBar ({find_bounds:?}) must lie inside ChatView viewport ({viewport_bounds:?})"
    );
    assert!(
        (f32::from(find_bounds.top() - viewport_bounds.top()) - 10.0).abs() <= 1.0,
        "FindBar must sit 10px from top of ChatView viewport: find={find_bounds:?}, viewport={viewport_bounds:?}"
    );
    assert!(
        (f32::from(viewport_bounds.right() - find_bounds.right()) - 14.0).abs() <= 1.0,
        "FindBar must sit 14px from right of ChatView viewport: find={find_bounds:?}, viewport={viewport_bounds:?}"
    );

    pane.update(visual_cx, |pane, cx| {
        pane.set_find_query("test", cx);
    });

    visual_cx.run_until_parked();

    pane.update(visual_cx, |pane, cx| {
        assert_eq!(pane.find_match_count(), 4);
        assert_eq!(pane.find_active_index(), Some(0));

        pane.find_next(cx);

        assert_eq!(pane.find_active_index(), Some(1));
    });

    visual_cx.run_until_parked();

    // Shift+Enter captured on FindBar moves to the previous match.
    visual_cx.simulate_keystrokes("shift-enter");
    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p.find_active_index()),
        Some(0)
    );

    pane.update(visual_cx, |pane, cx| {
        // Wrap to last match when moving backwards from first match without earlier history.
        pane.find_prev(cx);

        assert_eq!(pane.find_active_index(), Some(3));

        // Case-sensitive mode restricts to exact lowercase "test" matches ("--tests" and "test").
        pane.toggle_find_case(cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(pane.read_with(visual_cx, |p, _| p.find_match_count()), 2);
    assert_eq!(
        pane.read_with(visual_cx, |p, _| p.find_active_index()),
        Some(0)
    );

    // Escape captured on FindBar closes it.
    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert!(!pane.read_with(visual_cx, |p, _| p.is_find_open()));
}

#[gpui::test]
async fn chat_view_renders_latex_math_blocks_without_redundant_redraws(cx: &mut TestAppContext) {
    use nmd_chat_ui::clear_math_cache;

    let (chat_id, pane, visual_cx) = mount_chat_view(cx, "chat-latex-math", "NiuMaDev");

    visual_cx.update(|_window, cx| clear_math_cache(cx));

    let items = vec![assistant_item(
        "a-math",
        1,
        concat!(
            "Inline $E = mc^2$ and display:\n\n",
            "$$\n\\sum_{i=1}^n i = \\frac{n(n+1)}{2}\n$$\n\n",
            "\\[\n\\int_0^1 x^2\\,dx = \\frac{1}{3}\n\\]\n\n",
            "$$\n\\nonexistentcmd{1}\n$$"
        ),
        false,
        1_000,
    )];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: items.len(),
                    total_items: items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "LaTeX Math".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    // Both valid display formulas render as math cards and the invalid one falls back cleanly.
    assert!(
        visual_cx
            .debug_bounds("assistant-a-math-math-card-1")
            .is_some(),
        "first display math block should render into a math card"
    );
    assert!(
        visual_cx
            .debug_bounds("assistant-a-math-math-card-2")
            .is_some(),
        "second display math block should render into a math card"
    );
    assert!(
        visual_cx
            .debug_bounds("assistant-a-math-math-fallback-3")
            .is_some(),
        "invalid LaTeX block should render fallback banner"
    );

    // Warm cache must not trigger any additional background dispatches or redraws.
    let settled_renders = pane.read_with(visual_cx, |pane, _| pane.render_count());

    visual_cx.run_until_parked();

    let after_idle_renders = pane.read_with(visual_cx, |pane, _| pane.render_count());

    assert_eq!(
        after_idle_renders, settled_renders,
        "warm math cache must not cause redundant GPUI redraws"
    );

    visual_cx.update(|_window, cx| clear_math_cache(cx));
}

#[gpui::test]
async fn chat_view_renders_inline_math_flow_with_find_and_zero_extra_redraws(
    cx: &mut TestAppContext,
) {
    use nmd_chat_ui::clear_math_cache;

    let (chat_id, pane, visual_cx) = mount_chat_view(cx, "chat-inline-math", "NiuMaDev");

    visual_cx.update(|_window, cx| clear_math_cache(cx));

    let items = vec![assistant_item(
        "a-inline",
        1,
        concat!(
            "## 能量公式 $E = mc^2$\n\n",
            "中文混排测试：当 $x > 0$ 时，分式 $\\frac{a + b}{c + d}$ 与 \\( \\alpha + \\beta \\) ",
            "以及 **加粗**、`code`、[链接](https://example.com) 和异常公式 $\\badmacro{1}$ 同行排版。\n\n",
            "| 名称 | 表达式 |\n| --- | --- |\n| 爱因斯坦 | $E = mc^2$ |"
        ),
        false,
        1_000,
    )];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: items.len(),
                    total_items: items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Inline LaTeX".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    // Find bar locates inline math matches across headings and table cells.
    pane.update_in(visual_cx, |pane, window, cx| {
        pane.open_find(window, cx);
        pane.set_find_query("mc^2", cx);
    });

    visual_cx.run_until_parked();

    pane.update(visual_cx, |pane, cx| {
        assert_eq!(pane.find_match_count(), 2);
        assert_eq!(pane.find_active_index(), Some(0));

        pane.close_find(cx);
    });

    visual_cx.run_until_parked();

    // Warm inline math cache must not schedule any background jobs or redraws when idle.
    let settled_renders = pane.read_with(visual_cx, |pane, _| pane.render_count());

    visual_cx.run_until_parked();

    let after_idle_renders = pane.read_with(visual_cx, |pane, _| pane.render_count());

    assert_eq!(
        after_idle_renders, settled_renders,
        "warm inline math cache must not trigger extra GPUI redraws"
    );

    visual_cx.update(|_window, cx| clear_math_cache(cx));
}

#[gpui::test]
fn wide_markdown_table_and_code_block_mount_horizontal_scroll_containers_without_redraw_churn(
    cx: &mut TestAppContext,
) {
    use gpui::MouseButton;

    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Dark));

    let chat_id = ChatId::from("chat-wide-table-code");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev".to_string(),
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let long_code_line = "let very_long_identifier_for_horizontal_scroll_testing = ".to_string()
        + &"segment_".repeat(28)
        + "end;";

    let md = format!(
        concat!(
            "| # | Column A Description | Column B Description | Col C | Col D | Col E | Col F | Col G | Col H | Col I |\n",
            "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n",
            "| 1 | Long explanation text A | Long explanation text B | 100 | 200 | 300 | 400 | 500 | 600 | 700 |\n\n",
            "```rust\n{}\n```\n\n",
            "```text\nshort line\n```"
        ),
        long_code_line
    );

    let items = vec![assistant_item("a-wide", 1, &md, false, 1_000)];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: items.len(),
                    total_items: items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Wide Table & Code".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let table_scroll_bounds = visual_cx
        .debug_bounds("assistant-a-wide-table-0-scroll")
        .expect("wide table HorizontalScrollArea must be mounted");

    let code_wrapped_bounds = visual_cx
        .debug_bounds("assistant-a-wide-code-1-scroll")
        .expect("wide code block body must be mounted");

    let short_code_bounds = visual_cx
        .debug_bounds("assistant-a-wide-code-2-scroll")
        .expect("short code block body must be mounted");

    let wrap_btn_bounds = visual_cx
        .debug_bounds("assistant-a-wide-code-1-wrap")
        .expect("wide code block header wrap toggle button must be mounted");

    assert!(f32::from(table_scroll_bounds.size.width) > 100.0);
    assert!(f32::from(code_wrapped_bounds.size.width) > 100.0);
    assert!(
        f32::from(code_wrapped_bounds.size.height)
            > f32::from(short_code_bounds.size.height) + 24.0,
        "code blocks must wrap by default so a long single line spans multiple lines (wrapped={} vs short={})",
        f32::from(code_wrapped_bounds.size.height),
        f32::from(short_code_bounds.size.height)
    );

    // Turning off word wrap on the wide code block mounts its horizontal scrollbar container.
    let wrap_pos = wrap_btn_bounds.center();

    visual_cx.simulate_mouse_down(wrap_pos, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(wrap_pos, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let code_scroll_bounds = visual_cx
        .debug_bounds("assistant-a-wide-code-1-scroll")
        .expect("unwrapped wide code block HorizontalScrollArea must be mounted");

    let short_code_after_toggle = visual_cx
        .debug_bounds("assistant-a-wide-code-2-scroll")
        .expect("short code block body must stay mounted");

    assert!(
        f32::from(code_scroll_bounds.size.height)
            > f32::from(short_code_after_toggle.size.height) + 6.0,
        "unwrapped wide code block must activate horizontal scrollbar track reservation (unwrapped={} vs short={})",
        f32::from(code_scroll_bounds.size.height),
        f32::from(short_code_after_toggle.size.height)
    );
    assert!(
        f32::from(code_scroll_bounds.size.height) < f32::from(code_wrapped_bounds.size.height),
        "unwrapped single-line code block must be shorter than its multi-line wrapped height (unwrapped={} vs wrapped={})",
        f32::from(code_scroll_bounds.size.height),
        f32::from(code_wrapped_bounds.size.height)
    );

    // Settled frames must not cause continuous redraws.
    let settled = pane.read_with(visual_cx, |pane, _| pane.render_count());

    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |pane, _| pane.render_count()),
        settled,
        "horizontal scrollbars in Markdown must not trigger idle redraw churn"
    );

    // Clicking the bottom scrollbar track and sending Shift + wheel on both table and code block
    // must run cleanly without panics or redraw storms.
    let table_track = point(
        table_scroll_bounds.right() - px(16.0),
        table_scroll_bounds.bottom() - px(6.0),
    );

    visual_cx.simulate_mouse_down(table_track, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(table_track, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx.simulate_event(ScrollEvent {
        position: code_scroll_bounds.center(),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-120.0))),
        modifiers: Modifiers {
            shift: true,
            ..Modifiers::none()
        },
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();

    let after_interact = pane.read_with(visual_cx, |pane, _| pane.render_count());

    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |pane, _| pane.render_count()),
        after_interact,
        "after horizontal scroll interaction, ChatView must settle with zero extra redraws"
    );

    // Toggling word wrap back on restores the multi-line wrapped height.
    let wrap_btn_again = visual_cx
        .debug_bounds("assistant-a-wide-code-1-wrap")
        .expect("wrap toggle button remains mounted");

    let wrap_pos_again = wrap_btn_again.center();

    visual_cx.simulate_mouse_down(wrap_pos_again, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(wrap_pos_again, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let code_rewrapped_bounds = visual_cx
        .debug_bounds("assistant-a-wide-code-1-scroll")
        .expect("rewrapped code block body must be mounted");

    assert!(
        (f32::from(code_rewrapped_bounds.size.height) - f32::from(code_wrapped_bounds.size.height))
            .abs()
            <= 1.0,
        "re-enabling word wrap must restore wrapped height (got {} vs {})",
        f32::from(code_rewrapped_bounds.size.height),
        f32::from(code_wrapped_bounds.size.height)
    );
}

#[gpui::test]
async fn clicking_transcript_image_then_releasing_or_moving_below_never_selects_text(
    cx: &mut TestAppContext,
) {
    use gpui::MouseButton;
    use nmd_base::id::BlobId;
    use nmd_chat_ui::{ImageByteLoader, ImageLightboxRequest, LoadedImageBytes, clear_image_cache};
    use nmd_protocol::chat::BlobRef;

    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    cx.update(|cx| {
        nmd_ui::init(cx, WindowAppearance::Light);
        nmd_i18n::UiLocale::init(cx, ResolvedLocale::En);
        clear_image_cache(cx);
    });

    let chat_id = ChatId::from("chat-image-click-no-selection");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let loader: ImageByteLoader = Arc::new(|_source| {
        Ok(LoadedImageBytes {
            bytes: TINY_PNG.to_vec(),
            media_type: Some("image/png".to_string()),
            reveal_path: None,
            file_stamp: None,
        })
    });

    let lightbox_requests = Arc::new(Mutex::new(Vec::<ImageLightboxRequest>::new()));
    let lightbox_sink = Arc::clone(&lightbox_requests);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event, _cx| {
            if let ChatViewEvent::OpenImageLightbox(req) = event {
                lightbox_sink.lock().push(req.clone());
            }
        })
        .detach();
    });

    let items = vec![
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u-img"),
            turn: 1,
            text: "Inspect this screenshot".to_string(),
            attachments: vec![BlobRef {
                blob_id: BlobId::from("blob-user-thumb"),
                media_type: "image/png".to_string(),
                byte_length: TINY_PNG.len() as u64,
            }],
            references: None,
            created_at_ms: 1_000,
        })),
        assistant_item(
            "a-img",
            1,
            "Intro paragraph above the image.\n\n![Inline Diagram](./diagram.png)\n\nFirst paragraph below the image that must never be accidentally selected.\n\nSecond paragraph further down in the transcript.",
            false,
            1_500,
        ),
    ];

    pane.update(visual_cx, |pane, cx| {
        pane.set_workspace_root(Some(SharedString::from("/repo")));
        pane.set_image_loader(loader);

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: items.len(),
                    total_items: items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    for _ in 0..40 {
        visual_cx.run_until_parked();

        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;

        if visual_cx
            .debug_bounds("assistant-a-img-md-img-1-inline-img-0")
            .is_some()
            && visual_cx.debug_bounds("user-u-img-att-img-0").is_some()
        {
            break;
        }
    }

    let inline_img_bounds = visual_cx
        .debug_bounds("assistant-a-img-md-img-1-inline-img-0")
        .expect("inline markdown image must render");

    let user_thumb_bounds = visual_cx
        .debug_bounds("user-u-img-att-img-0")
        .expect("user attachment thumbnail must render");

    // Pick a point well below the inline image inside the following transcript paragraphs.
    let below_pos = point(
        inline_img_bounds.center().x + px(80.0),
        inline_img_bounds.bottom() + px(70.0),
    );

    // 1. Click the inline image (down + frame + up), then simulate a mouse-up below it (as
    //    happens after clicking the lightbox backdrop to dismiss) and an unpressed mouse-move.
    visual_cx.simulate_mouse_down(
        inline_img_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    visual_cx.simulate_mouse_up(
        inline_img_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    assert_eq!(
        lightbox_requests.lock().len(),
        1,
        "clicking inline image must request lightbox"
    );

    visual_cx.simulate_mouse_up(below_pos, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p.selected_text()),
        "",
        "releasing mouse below inline image after opening lightbox must not select transcript text"
    );

    visual_cx.simulate_mouse_move(below_pos, None, Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p.selected_text()),
        "",
        "moving unpressed cursor after opening lightbox must not select transcript text"
    );

    // 2. Same check for user bubble thumbnail strip images.
    visual_cx.simulate_mouse_down(
        user_thumb_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    visual_cx.simulate_mouse_up(
        user_thumb_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    assert_eq!(
        lightbox_requests.lock().len(),
        2,
        "clicking user thumbnail must request lightbox"
    );

    visual_cx.simulate_mouse_up(below_pos, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p.selected_text()),
        "",
        "releasing mouse below user thumbnail after opening lightbox must not select transcript text"
    );
}

#[gpui::test]
async fn unpressed_mouse_move_never_fabricates_or_extends_selection(cx: &mut TestAppContext) {
    use gpui::MouseButton;

    let (chat_id, pane, visual_cx) =
        mount_chat_view(cx, "chat-released-move-selection", "NiuMaDev");

    let items = vec![
        user_item("u1", 1, "Question", 1_000),
        assistant_item(
            "a1",
            1,
            "Alpha beta gamma delta epsilon.\n\nZeta eta theta iota kappa.",
            false,
            1_500,
        ),
    ];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: items.len(),
                    total_items: items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let first_para = pane
        .read_with(visual_cx, |p, _| p.segment_bounds(1, 0))
        .expect("first paragraph bounds");

    let second_para = pane
        .read_with(visual_cx, |p, _| p.segment_bounds(1, 1))
        .expect("second paragraph bounds");

    // Case 1: MouseDown without any dragged selection, followed by an unpressed MouseMove
    // (as if MouseUp were lost) must clear the pending drag instead of selecting text.
    visual_cx.simulate_mouse_down(first_para.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx.simulate_mouse_move(second_para.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p.selected_text()),
        "",
        "unpressed MouseMove after an undragged MouseDown must not create a text selection"
    );

    // Case 2: A real drag within paragraph 1, followed by an unpressed MouseMove onto
    // paragraph 2 (lost MouseUp) must preserve the dragged selection without extending it
    // into paragraph 2.
    let drag_start = point(first_para.left() + px(2.0), first_para.center().y);
    let drag_mid = point(first_para.left() + px(50.0), first_para.center().y);

    visual_cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(drag_mid, Some(MouseButton::Left), Modifiers::none());
    visual_cx.run_until_parked();

    let before_release_move = pane.read_with(visual_cx, |p, _| p.selected_text());

    assert!(
        !before_release_move.is_empty(),
        "real drag must produce a non-empty selection"
    );
    assert!(
        !before_release_move.contains("Zeta"),
        "real drag stayed in first paragraph"
    );

    visual_cx.simulate_mouse_move(second_para.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p.selected_text()),
        before_release_move,
        "unpressed MouseMove must preserve existing drag selection without extending to cursor"
    );
}

#[gpui::test]
async fn streaming_work_group_collapses_multiline_tool_title_and_constrains_header(
    cx: &mut TestAppContext,
) {
    let (chat_id, pane, visual_cx) =
        mount_chat_view(cx, "chat-streaming-multiline-title", "NiuMaDev");

    let multiline_title = "Run \"C:\\\\Program Files\\\\PowerShell\\\\7\\\\pwsh.exe\" -Command \"@'\nimport os, glob, json\nprint('hello')\"";

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    user_item("u1", 1, "Run diagnostic script", 1_750_000_000_000),
                    tool_item(
                        "t1",
                        1,
                        ToolCallType::Execute,
                        ToolCallStatus::InProgress,
                        multiline_title,
                        None,
                        1_750_000_001_000,
                    ),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Prompting,
                    title: "Streaming Multiline".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let work_key = pane.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::WorkGroup(wg) => {
                    assert!(wg.streaming, "work group must be streaming");
                    assert!(
                        !wg.focus_label.contains('\n') && !wg.focus_label.contains('\r'),
                        "streaming work group focus_label must be single-line: {:?}",
                        wg.focus_label
                    );
                    assert!(
                        wg.focus_label.contains("import os, glob, json"),
                        "collapsed focus_label must retain subsequent line content: {:?}",
                        wg.focus_label
                    );

                    for group in &wg.semantic_groups {
                        for step in &group.steps {
                            if let WorkStep::Command { summary, .. } = step {
                                assert!(
                                    !summary.contains('\n') && !summary.contains('\r'),
                                    "command step summary must be single-line: {summary:?}"
                                );
                            }
                        }
                    }

                    Some(wg.key.clone())
                }
                _ => None,
            })
            .expect("streaming work group row")
    });

    let root_selector: &'static str =
        Box::leak(format!("work-group-root:{work_key}").into_boxed_str());

    let header_selector: &'static str =
        Box::leak(format!("work-group-header:{work_key}").into_boxed_str());

    let root_bounds = visual_cx
        .debug_bounds(root_selector)
        .expect("streaming work group root bounds");

    let header_bounds = visual_cx
        .debug_bounds(header_selector)
        .expect("streaming work group header bounds");

    assert!(
        header_bounds.right() <= root_bounds.right() + px(0.5),
        "streaming work group header must stay within root bounds (header={header_bounds:?}, root={root_bounds:?})"
    );
}

#[gpui::test]
fn work_group_keeps_viewed_images_visible_when_expanded(cx: &mut TestAppContext) {
    use std::sync::Arc;

    use nmd_chat_ui::{ImageByteLoader, ImageLightboxRequest, LoadedImageBytes, clear_image_cache};
    use parking_lot::Mutex;

    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8,
        0xCF, 0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89, 0x99, 0x3D, 0x1D, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    init_chat_ui_test(cx);

    cx.update(clear_image_cache);

    let chat_id = ChatId::from("chat-viewed-work-images");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let loader: ImageByteLoader = Arc::new(|_source| {
        Ok(LoadedImageBytes {
            bytes: TINY_PNG.to_vec(),
            media_type: Some("image/png".to_string()),
            reveal_path: None,
            file_stamp: None,
        })
    });

    let lightbox_requests = Arc::new(Mutex::new(Vec::<ImageLightboxRequest>::new()));
    let lightbox_sink = Arc::clone(&lightbox_requests);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event, _cx| {
            if let ChatViewEvent::OpenImageLightbox(req) = event {
                lightbox_sink.lock().push(req.clone());
            }
        })
        .detach();
    });

    pane.update(visual_cx, |pane, cx| {
        pane.set_workspace_root(Some(SharedString::from("/repo")));
        pane.set_image_loader(loader);

        let mut read_first = tool_item(
            "t-read-1",
            1,
            ToolCallType::Read,
            ToolCallStatus::Completed,
            "Read shot1.png",
            None,
            1_750_000_001_000,
        );

        if let TranscriptItem::ToolCall(tc) = &mut read_first {
            tc.name = "read".to_string();

            tc.locations = vec![
                ToolLocation {
                    path: "docs/shot1.png".to_string(),
                    line: None,
                },
                ToolLocation {
                    path: "docs/shot1.png".to_string(),
                    line: None,
                },
            ];
        }

        let mut view_second = tool_item(
            "t-view-2",
            1,
            ToolCallType::Other,
            ToolCallStatus::Completed,
            "View shot2.png",
            None,
            1_750_000_002_000,
        );

        if let TranscriptItem::ToolCall(tc) = &mut view_second {
            tc.name = "view_image".to_string();

            tc.locations = vec![ToolLocation {
                path: "docs/shot2.png".to_string(),
                line: None,
            }];
        }

        let mut failed_read = tool_item(
            "t-read-fail",
            1,
            ToolCallType::Read,
            ToolCallStatus::Failed,
            "Read missing.png",
            None,
            1_750_000_003_000,
        );

        if let TranscriptItem::ToolCall(tc) = &mut failed_read {
            tc.name = "read".to_string();

            tc.locations = vec![ToolLocation {
                path: "docs/missing.png".to_string(),
                line: None,
            }];
        }

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 4,
                    total_items: 4,
                },
                items: vec![
                    user_item("u1", 1, "Inspect screenshots", 1_750_000_000_000),
                    read_first,
                    view_second,
                    failed_read,
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Idle,
                    title: "Viewed Images".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    let work_key = pane.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::WorkGroup(wg) => {
                    assert_eq!(
                        wg.viewed_images.len(),
                        2,
                        "failed reads must be skipped and duplicate paths deduplicated"
                    );

                    Some(wg.key.clone())
                }
                _ => None,
            })
            .expect("work group row")
    });

    let strip_sel: &'static str =
        Box::leak(format!("work-group-viewed-images:{work_key}").into_boxed_str());

    let tile1_sel: &'static str = Box::leak(format!("{work_key}-viewed-1").into_boxed_str());

    assert!(
        visual_cx.debug_bounds(strip_sel).is_some(),
        "collapsed work group must display viewed-images strip"
    );

    let tile1_bounds = visual_cx
        .debug_bounds(tile1_sel)
        .expect("second viewed image tile bounds");

    visual_cx.simulate_click(tile1_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    let requests = lightbox_requests.lock().clone();

    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].images.len(), 2);
    assert_eq!(requests[0].initial_index, 1);

    // Expanding the WorkGroup must keep the viewed-images strip visible below the expanded tree.
    pane.update(visual_cx, |pane, cx| {
        pane.toggle_work_group(work_key.clone(), cx);
    });

    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    let reveal_sel: &'static str =
        Box::leak(format!("work-group-reveal:{work_key}").into_boxed_str());

    let reveal_bounds = visual_cx
        .debug_bounds(reveal_sel)
        .expect("expanded work group tree must be mounted");

    let expanded_strip_bounds = visual_cx
        .debug_bounds(strip_sel)
        .expect("expanding work group must keep viewed-images strip visible");

    assert!(
        reveal_bounds.bottom() <= expanded_strip_bounds.top(),
        "viewed-images strip must sit below the expanded step tree"
    );

    // Collapsing again keeps the strip visible.
    pane.update(visual_cx, |pane, cx| {
        pane.toggle_work_group(work_key, cx);
    });

    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds(strip_sel).is_some(),
        "collapsing work group again must keep viewed-images strip visible"
    );

    cx.update(clear_image_cache);
}

#[gpui::test]
fn markdown_gallery_non_image_file_chip_and_external_click_to_load(cx: &mut TestAppContext) {
    use std::sync::Arc;

    use nmd_chat_ui::{
        ImageByteLoader, ImageLightboxRequest, ImageSourceRef, LoadedImageBytes, clear_image_cache,
    };
    use parking_lot::Mutex;

    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8,
        0xCF, 0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89, 0x99, 0x3D, 0x1D, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    init_chat_ui_test(cx);

    cx.update(clear_image_cache);

    let chat_id = ChatId::from("chat-md-gallery-and-external");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let loaded_sources = Arc::new(Mutex::new(Vec::<ImageSourceRef>::new()));
    let loaded_sink = Arc::clone(&loaded_sources);

    let loader: ImageByteLoader = Arc::new(move |source| {
        loaded_sink.lock().push(source.clone());

        Ok(LoadedImageBytes {
            bytes: TINY_PNG.to_vec(),
            media_type: Some("image/png".to_string()),
            reveal_path: None,
            file_stamp: None,
        })
    });

    let lightbox_requests = Arc::new(Mutex::new(Vec::<ImageLightboxRequest>::new()));
    let lightbox_sink = Arc::clone(&lightbox_requests);
    let opened_files = Arc::new(Mutex::new(Vec::<SharedString>::new()));
    let files_sink = Arc::clone(&opened_files);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event, _cx| match event {
            ChatViewEvent::OpenImageLightbox(req) => lightbox_sink.lock().push(req.clone()),
            ChatViewEvent::OpenFile(path) => files_sink.lock().push(path.clone()),
            _ => {}
        })
        .detach();
    });

    let markdown = concat!(
        "![One](./a.png)\n\n",
        "<img src=\"./b.png\" alt=\"Two\" width=\"240\" height=\"120\">\n\n",
        "![Config](./Cargo.toml)\n\n",
        "![Remote](https://example.com/pic.png)"
    );

    pane.update(visual_cx, |pane, cx| {
        pane.set_workspace_root(Some(SharedString::from("/repo")));
        pane.set_image_loader(loader);

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    user_item("u1", 1, "Show assets", 1_750_000_000_000),
                    assistant_item("a1", 1, markdown, false, 1_750_000_001_000),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Idle,
                    title: "Gallery & External".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    let row_key = pane.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::AssistantMarkdown(md) => Some(md.key.clone()),
                _ => None,
            })
            .expect("assistant row")
    });

    // External image must NOT be auto-fetched while auto_load_external_images is false.
    assert!(
        !loaded_sources
            .lock()
            .iter()
            .any(|src| matches!(src, ImageSourceRef::RemoteUrl { .. })),
        "external image must not be fetched before user clicks Load image"
    );

    // Non-image local markdown target degrades to clickable file chip (block idx 2).
    let file_chip_sel: &'static str = Box::leak(format!("{row_key}-img-file-2").into_boxed_str());

    let file_chip_bounds = visual_cx
        .debug_bounds(file_chip_sel)
        .expect("non-image markdown target must render as file link chip");

    visual_cx.simulate_click(file_chip_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        opened_files.lock().as_slice(),
        &[SharedString::from("/repo/Cargo.toml")]
    );

    // Clicking the second HTML image (block idx 1) opens the unified 2-image message gallery at index 1.
    let img2_sel: &'static str =
        Box::leak(format!("{row_key}-md-img-1-inline-img-0").into_boxed_str());

    let img2_bounds = visual_cx
        .debug_bounds(img2_sel)
        .expect("HTML img with authored width/height must render");

    assert!((f32::from(img2_bounds.size.width) - 240.0).abs() <= 2.0);
    assert!((f32::from(img2_bounds.size.height) - 120.0).abs() <= 2.0);

    visual_cx.simulate_click(img2_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    {
        let reqs = lightbox_requests.lock();

        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].images.len(), 2);
        assert_eq!(reqs[0].initial_index, 1);
    }

    // Clicking "Load image" on external image card (block idx 3) loads it inline via RemoteUrl.
    let load_btn_sel: &'static str =
        Box::leak(format!("{row_key}-ext-img-load-3").into_boxed_str());

    let load_btn_bounds = visual_cx
        .debug_bounds(load_btn_sel)
        .expect("external image card must expose Load image button");

    visual_cx.simulate_click(load_btn_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    assert!(
        loaded_sources.lock().iter().any(|src| matches!(
            src,
            ImageSourceRef::RemoteUrl { url } if url.as_ref() == "https://example.com/pic.png"
        )),
        "clicking Load image must fetch RemoteUrl"
    );

    let ext_inline_sel: &'static str =
        Box::leak(format!("{row_key}-md-img-3-inline-img-0").into_boxed_str());

    let ext_inline_bounds = visual_cx
        .debug_bounds(ext_inline_sel)
        .expect("loaded external image must render inline");

    visual_cx.simulate_click(ext_inline_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    let reqs = lightbox_requests.lock();

    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[1].images.len(), 3);
    assert_eq!(reqs[1].initial_index, 2);

    cx.update(clear_image_cache);
}

#[gpui::test]
fn local_image_rewrite_revalidates_without_flicker_or_spurious_redraw(cx: &mut TestAppContext) {
    use std::io::Cursor;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
    use nmd_chat_ui::{ImageByteLoader, LoadedImageBytes, LocalFileStamp, clear_image_cache};

    fn make_png(w: u32, h: u32) -> Vec<u8> {
        let img = RgbaImage::from_pixel(w, h, Rgba([40, 120, 220, 255]));

        let mut out = Cursor::new(Vec::new());

        DynamicImage::ImageRgba8(img)
            .write_to(&mut out, ImageFormat::Png)
            .expect("encode png");

        out.into_inner()
    }

    init_chat_ui_test(cx);

    cx.update(clear_image_cache);

    let chat_id = ChatId::from("chat-local-rewrite-refresh");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let png_v1 = Arc::new(make_png(120, 120));
    let png_v2 = Arc::new(make_png(240, 120));
    let version = Arc::new(AtomicU64::new(1));
    let version_for_loader = Arc::clone(&version);

    let loader: ImageByteLoader = Arc::new(move |_source| {
        let v = version_for_loader.load(Ordering::Acquire);

        let bytes = if v == 1 {
            png_v1.as_ref().clone()
        } else {
            png_v2.as_ref().clone()
        };

        Ok(LoadedImageBytes {
            bytes,
            media_type: Some("image/png".to_string()),
            reveal_path: None,
            file_stamp: Some(LocalFileStamp {
                len: v * 100,
                modified_nanos: u128::from(v),
            }),
        })
    });

    pane.update(visual_cx, |pane, cx| {
        pane.set_workspace_root(Some(SharedString::from("/repo")));
        pane.set_image_loader(loader);

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    user_item("u1", 1, "Generate chart", 1_750_000_000_000),
                    assistant_item("a1", 1, "![Chart](./chart.png)", false, 1_750_000_001_000),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Idle,
                    title: "Rewrite Refresh".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    let row_key = pane.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::AssistantMarkdown(md) => Some(md.key.clone()),
                _ => None,
            })
            .expect("assistant row")
    });

    let img_sel: &'static str =
        Box::leak(format!("{row_key}-md-img-0-inline-img-0").into_boxed_str());

    let bounds_v1 = visual_cx.debug_bounds(img_sel).expect("v1 chart bounds");

    assert!((f32::from(bounds_v1.size.width) - 120.0).abs() <= 2.0);
    assert!((f32::from(bounds_v1.size.height) - 120.0).abs() <= 2.0);

    // Advance epoch WITHOUT changing file stamp -> background revalidation must NOT trigger a redraw.
    pane.update(visual_cx, |pane, cx| {
        pane.bump_local_media_epoch();

        cx.notify();
    });

    visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    let renders_after_trigger = pane.read_with(visual_cx, |pane, _| pane.render_count());

    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(
        pane.read_with(visual_cx, |pane, _| pane.render_count()),
        renders_after_trigger,
        "unchanged local image revalidation must not emit a spurious cx.notify()"
    );

    // Rewrite image on disk (v2: 240x120) and advance epoch via completed Execute tool patch.
    version.store(2, Ordering::Release);

    pane.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 1,
                to_revision: 2,
                ops: vec![ViewOp::SpliceItems {
                    from_index: 2,
                    delete_count: 0,
                    items: vec![tool_item(
                        "t-regen",
                        2,
                        ToolCallType::Execute,
                        ToolCallStatus::Completed,
                        "python plot.py",
                        None,
                        1_750_000_002_000,
                    )],
                }],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    let bounds_v2 = visual_cx.debug_bounds(img_sel).expect("v2 chart bounds");

    assert!(
        (f32::from(bounds_v2.size.width) - 240.0).abs() <= 2.0,
        "rewritten local image must refresh to updated dimensions (got {:?})",
        bounds_v2.size
    );
    assert!((f32::from(bounds_v2.size.height) - 120.0).abs() <= 2.0);

    cx.update(clear_image_cache);
}

#[gpui::test]
fn inline_image_context_menu_actions_and_escape_dismiss(cx: &mut TestAppContext) {
    use std::io::Cursor;
    use std::sync::Arc;
    use std::{env, fs, process};

    use gpui::MouseButton;
    use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
    use nmd_chat_ui::{
        ImageActionNotice, ImageByteLoader, ImageLightboxRequest, LoadedImageBytes,
        clear_image_cache,
    };
    use parking_lot::Mutex;

    fn make_png(w: u32, h: u32) -> Vec<u8> {
        let img = RgbaImage::from_pixel(w, h, Rgba([60, 140, 220, 255]));

        let mut out = Cursor::new(Vec::new());

        DynamicImage::ImageRgba8(img)
            .write_to(&mut out, ImageFormat::Png)
            .expect("encode png");

        out.into_inner()
    }

    init_chat_ui_test(cx);

    cx.update(clear_image_cache);

    let chat_id = ChatId::from("chat-image-context-menu");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let png_bytes = Arc::new(make_png(120, 80));
    let png_for_loader = Arc::clone(&png_bytes);

    let loader: ImageByteLoader = Arc::new(move |_source| {
        Ok(LoadedImageBytes {
            bytes: png_for_loader.as_ref().clone(),
            media_type: Some("image/png".to_string()),
            reveal_path: None,
            file_stamp: None,
        })
    });

    let lightbox_requests = Arc::new(Mutex::new(Vec::<ImageLightboxRequest>::new()));
    let copied_texts = Arc::new(Mutex::new(Vec::<SharedString>::new()));
    let opened_files = Arc::new(Mutex::new(Vec::<SharedString>::new()));
    let revealed_files = Arc::new(Mutex::new(Vec::<SharedString>::new()));
    let opened_urls = Arc::new(Mutex::new(Vec::<SharedString>::new()));
    let image_notices = Arc::new(Mutex::new(Vec::<ImageActionNotice>::new()));

    let lightbox_sink = Arc::clone(&lightbox_requests);
    let copy_sink = Arc::clone(&copied_texts);
    let open_file_sink = Arc::clone(&opened_files);
    let reveal_file_sink = Arc::clone(&revealed_files);
    let open_url_sink = Arc::clone(&opened_urls);
    let notice_sink = Arc::clone(&image_notices);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event, _cx| match event {
            ChatViewEvent::OpenImageLightbox(req) => lightbox_sink.lock().push(req.clone()),
            ChatViewEvent::CopyText(text) => copy_sink.lock().push(text.clone()),
            ChatViewEvent::OpenFile(path) => open_file_sink.lock().push(path.clone()),
            ChatViewEvent::RevealFile(path) => reveal_file_sink.lock().push(path.clone()),
            ChatViewEvent::OpenUrl(url) => open_url_sink.lock().push(url.clone()),
            ChatViewEvent::ImageActionNotice(notice) => notice_sink.lock().push(notice.clone()),
            _ => {}
        })
        .detach();
    });

    let markdown = "![Diagram](./docs/diagram.png)\n\n![Remote](https://example.com/remote.png)";

    pane.update(visual_cx, |pane, cx| {
        pane.set_workspace_root(Some(SharedString::from("/repo")));
        pane.set_image_loader(loader);
        pane.set_auto_load_external_images(true, cx);

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    user_item("u1", 1, "Inspect images", 1_750_000_000_000),
                    assistant_item("a1", 1, markdown, false, 1_750_000_001_000),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Idle,
                    title: "Context Menu".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    let row_key = pane.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::AssistantMarkdown(md) => Some(md.key.clone()),
                _ => None,
            })
            .expect("assistant row")
    });

    let local_sel: &'static str =
        Box::leak(format!("{row_key}-md-img-0-inline-img-0").into_boxed_str());

    let remote_sel: &'static str =
        Box::leak(format!("{row_key}-md-img-1-inline-img-0").into_boxed_str());

    let local_bounds = visual_cx
        .debug_bounds(local_sel)
        .expect("local inline image bounds");

    let remote_bounds = visual_cx
        .debug_bounds(remote_sel)
        .expect("remote inline image bounds");

    let right_click = |visual_cx: &mut VisualTestContext, pos| {
        visual_cx.simulate_mouse_down(pos, MouseButton::Right, Modifiers::none());
        visual_cx.run_until_parked();
        visual_cx.simulate_mouse_up(pos, MouseButton::Right, Modifiers::none());
        visual_cx.run_until_parked();
    };

    let click_menu_item = |visual_cx: &mut VisualTestContext, selector: &'static str| {
        let bounds = visual_cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("expected menu item {selector}"));

        visual_cx.simulate_click(bounds.center(), Modifiers::none());
        visual_cx.run_until_parked();
    };

    // 1. Right-click local image -> local menu items shown, URL items hidden.
    right_click(visual_cx, local_bounds.center());

    assert!(
        visual_cx
            .debug_bounds("transcript-image-context-menu")
            .is_some()
    );
    assert!(visual_cx.debug_bounds("image-context-view").is_some());
    assert!(visual_cx.debug_bounds("image-context-copy").is_some());
    assert!(visual_cx.debug_bounds("image-context-save").is_some());
    assert!(visual_cx.debug_bounds("image-context-copy-path").is_some());
    assert!(
        visual_cx
            .debug_bounds("image-context-copy-relative-path")
            .is_some()
    );
    assert!(visual_cx.debug_bounds("image-context-open-file").is_some());
    assert!(
        visual_cx
            .debug_bounds("image-context-reveal-file")
            .is_some()
    );
    assert!(visual_cx.debug_bounds("image-context-copy-url").is_none());
    assert!(visual_cx.debug_bounds("image-context-open-url").is_none());

    // View image opens the unified 2-image Lightbox at index 0 and dismisses menu.
    click_menu_item(visual_cx, "image-context-view");

    assert!(
        visual_cx
            .debug_bounds("transcript-image-context-menu")
            .is_none()
    );
    assert_eq!(lightbox_requests.lock().len(), 1);
    assert_eq!(lightbox_requests.lock()[0].images.len(), 2);
    assert_eq!(lightbox_requests.lock()[0].initial_index, 0);

    // 2. Copy relative path, copy full path, open file, reveal file.
    right_click(visual_cx, local_bounds.center());
    click_menu_item(visual_cx, "image-context-copy-relative-path");

    right_click(visual_cx, local_bounds.center());
    click_menu_item(visual_cx, "image-context-copy-path");

    right_click(visual_cx, local_bounds.center());
    click_menu_item(visual_cx, "image-context-open-file");

    right_click(visual_cx, local_bounds.center());
    click_menu_item(visual_cx, "image-context-reveal-file");

    assert_eq!(
        copied_texts.lock().as_slice(),
        &[
            SharedString::from("docs/diagram.png"),
            SharedString::from("/repo/docs/diagram.png"),
        ]
    );
    assert_eq!(
        opened_files.lock().as_slice(),
        &[SharedString::from("/repo/docs/diagram.png")]
    );
    assert_eq!(
        revealed_files.lock().as_slice(),
        &[SharedString::from("/repo/docs/diagram.png")]
    );

    // 3. Copy image writes clipboard and emits ImageActionNotice::Copied.
    right_click(visual_cx, local_bounds.center());
    click_menu_item(visual_cx, "image-context-copy");

    assert!(
        image_notices
            .lock()
            .iter()
            .any(|notice| matches!(notice, ImageActionNotice::Copied)),
        "copy image must emit Copied notice"
    );
    assert!(
        visual_cx.read_from_clipboard().is_some(),
        "copy image must populate clipboard"
    );

    // 4. Save image prompts for a new path, writes bytes, and emits Saved notice.
    let save_dir = env::temp_dir().join(format!("nmd-image-ctx-save-test-{}", process::id()));

    let _ = fs::remove_dir_all(&save_dir);

    fs::create_dir_all(&save_dir).expect("create temp save dir");

    let target_file = save_dir.join("saved-diagram.png");
    let target_for_prompt = target_file.clone();

    right_click(visual_cx, local_bounds.center());
    click_menu_item(visual_cx, "image-context-save");

    assert!(
        visual_cx.did_prompt_for_new_path(),
        "Save image must invoke native save dialog"
    );

    visual_cx.simulate_new_path_selection(move |_dir| Some(target_for_prompt));
    visual_cx.run_until_parked();

    assert_eq!(
        fs::read(&target_file).expect("read saved image bytes"),
        png_bytes.as_ref().as_slice()
    );
    assert!(
        image_notices.lock().iter().any(|notice| matches!(
            notice,
            ImageActionNotice::Saved(name) if name.as_ref() == "saved-diagram.png"
        )),
        "Save image must emit Saved notice with filename"
    );

    let _ = fs::remove_dir_all(&save_dir);

    // 5. Right-click remote image shows URL items and omits local file items.
    right_click(visual_cx, remote_bounds.center());

    assert!(visual_cx.debug_bounds("image-context-copy-url").is_some());
    assert!(visual_cx.debug_bounds("image-context-open-url").is_some());
    assert!(visual_cx.debug_bounds("image-context-open-file").is_none());

    click_menu_item(visual_cx, "image-context-open-url");

    assert_eq!(
        opened_urls.lock().as_slice(),
        &[SharedString::from("https://example.com/remote.png")]
    );

    // 6. Escape dismisses an open image context menu.
    right_click(visual_cx, remote_bounds.center());

    assert!(
        visual_cx
            .debug_bounds("transcript-image-context-menu")
            .is_some()
    );

    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("transcript-image-context-menu")
            .is_none(),
        "Escape must close open image context menu"
    );

    cx.update(clear_image_cache);
}

#[gpui::test]
fn user_bubble_standalone_media_and_collage_layout(cx: &mut TestAppContext) {
    use std::io::Cursor;
    use std::sync::Arc;

    use gpui::MouseButton;
    use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
    use nmd_base::id::BlobId;
    use nmd_chat_ui::{ImageByteLoader, ImageLightboxRequest, LoadedImageBytes, clear_image_cache};
    use nmd_protocol::chat::BlobRef;
    use parking_lot::Mutex;

    fn make_png(w: u32, h: u32) -> Vec<u8> {
        let img = RgbaImage::from_pixel(w, h, Rgba([90, 160, 210, 255]));

        let mut out = Cursor::new(Vec::new());

        DynamicImage::ImageRgba8(img)
            .write_to(&mut out, ImageFormat::Png)
            .expect("encode png");

        out.into_inner()
    }

    fn make_blob(id: &str, len: u64) -> BlobRef {
        BlobRef {
            blob_id: BlobId::from(id),
            media_type: "image/png".to_string(),
            byte_length: len,
        }
    }

    init_chat_ui_test(cx);

    cx.update(clear_image_cache);

    let chat_id = ChatId::from("chat-user-collage");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let wide_png = Arc::new(make_png(640, 320));
    let wide_for_loader = Arc::clone(&wide_png);

    let loader: ImageByteLoader = Arc::new(move |_source| {
        Ok(LoadedImageBytes {
            bytes: wide_for_loader.as_ref().clone(),
            media_type: Some("image/png".to_string()),
            reveal_path: None,
            file_stamp: None,
        })
    });

    let lightbox_requests = Arc::new(Mutex::new(Vec::<ImageLightboxRequest>::new()));
    let lightbox_sink = Arc::clone(&lightbox_requests);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event, _cx| {
            if let ChatViewEvent::OpenImageLightbox(req) = event {
                lightbox_sink.lock().push(req.clone());
            }
        })
        .detach();
    });

    let png_len = wide_png.len() as u64;

    let single_image_user = TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: "u-single".into(),
        turn: 1,
        text: String::new(),
        attachments: vec![make_blob("blob-single", png_len)],
        references: None,
        created_at_ms: 1_750_000_000_000,
    }));

    let mixed_three_user = TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: "u-collage".into(),
        turn: 2,
        text: "Look at these three screenshots".to_string(),
        attachments: vec![
            make_blob("blob-c0", png_len),
            make_blob("blob-c1", png_len),
            make_blob("blob-c2", png_len),
        ],
        references: None,
        created_at_ms: 1_750_000_001_000,
    }));

    let five_image_user = TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: "u-five".into(),
        turn: 3,
        text: String::new(),
        attachments: vec![
            make_blob("blob-f0", png_len),
            make_blob("blob-f1", png_len),
            make_blob("blob-f2", png_len),
            make_blob("blob-f3", png_len),
            make_blob("blob-f4", png_len),
        ],
        references: None,
        created_at_ms: 1_750_000_002_000,
    }));

    pane.update(visual_cx, |pane, cx| {
        pane.set_image_loader(loader);

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 3,
                    total_items: 3,
                },
                items: vec![single_image_user, mixed_three_user, five_image_user],
                slots: ViewSlots {
                    phase: ChatPhase::Idle,
                    title: "User Collage".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    // 1. Pure single image: media frame exists, text bubble shell is omitted, 2:1 ratio -> 320x160.
    let single_media = visual_cx
        .debug_bounds("user-media:user-u-single")
        .expect("single-image user media block must render");

    assert!(
        visual_cx
            .debug_bounds("user-bubble:user-u-single")
            .is_none(),
        "image-only user message must omit text bubble shell"
    );
    assert!(
        (f32::from(single_media.size.width) - 320.0).abs() <= 4.0,
        "2:1 single image should scale to ~320px width, got {:?}",
        single_media.size
    );
    assert!(
        (f32::from(single_media.size.height) - 160.0).abs() <= 4.0,
        "2:1 single image should preserve natural ratio (~160px height), got {:?}",
        single_media.size
    );

    // Right-clicking the user attachment opens the image context menu.
    let single_tile = visual_cx
        .debug_bounds("user-u-single-att-img-0")
        .expect("single user attachment tile");

    visual_cx.simulate_mouse_down(single_tile.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();
    visual_cx.simulate_mouse_up(single_tile.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("transcript-image-context-menu")
            .is_some(),
        "right-clicking user attachment must open image context menu"
    );

    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    // 2. Mixed 3-image message: media collage sits above text bubble; hero left + 2 stacked right.
    let collage_media = visual_cx
        .debug_bounds("user-media:user-u-collage")
        .expect("3-image collage media frame");

    let collage_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-collage")
        .expect("mixed user text bubble");

    assert!(
        collage_media.bottom() <= collage_bubble.top(),
        "media collage must sit above the text bubble"
    );

    let tile0 = visual_cx
        .debug_bounds("user-u-collage-att-img-0")
        .expect("collage hero tile");

    let tile1 = visual_cx
        .debug_bounds("user-u-collage-att-img-1")
        .expect("collage top-right tile");

    let tile2 = visual_cx
        .debug_bounds("user-u-collage-att-img-2")
        .expect("collage bottom-right tile");

    assert!(tile0.right() <= tile1.left());
    assert!(tile1.bottom() <= tile2.top());
    assert!(f32::from(tile0.size.height) > f32::from(tile1.size.height) * 1.5);

    visual_cx.simulate_click(tile2.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(lightbox_requests.lock().len(), 1);
    assert_eq!(lightbox_requests.lock()[0].images.len(), 3);
    assert_eq!(lightbox_requests.lock()[0].initial_index, 2);

    // 3. Odd 5-image collage: final lone tile spans full collage width.
    let five_pair_left = visual_cx
        .debug_bounds("user-u-five-att-img-0")
        .expect("5-image pair tile 0");

    let five_lone = visual_cx
        .debug_bounds("user-u-five-att-img-4")
        .expect("5-image final lone tile");

    assert!(
        f32::from(five_lone.size.width) > f32::from(five_pair_left.size.width) * 1.8,
        "odd final collage tile should span full width (lone={:?}, pair={:?})",
        five_lone.size,
        five_pair_left.size
    );

    cx.update(clear_image_cache);
}

#[gpui::test]
fn failed_remote_inline_image_offers_open_in_browser_fallback(cx: &mut TestAppContext) {
    use std::sync::Arc;

    use nmd_chat_ui::{ImageByteLoader, clear_image_cache};
    use parking_lot::Mutex;

    init_chat_ui_test(cx);

    cx.update(clear_image_cache);

    let chat_id = ChatId::from("chat-failed-remote-fallback");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let loader: ImageByteLoader = Arc::new(|_source| Err("HTTP 403 Forbidden".to_string()));
    let opened_urls = Arc::new(Mutex::new(Vec::<SharedString>::new()));
    let url_sink = Arc::clone(&opened_urls);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event, _cx| {
            if let ChatViewEvent::OpenUrl(url) = event {
                url_sink.lock().push(url.clone());
            }
        })
        .detach();
    });

    pane.update(visual_cx, |pane, cx| {
        pane.set_image_loader(loader);
        pane.set_auto_load_external_images(true, cx);

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    user_item("u1", 1, "Load remote", 1_750_000_000_000),
                    assistant_item(
                        "a1",
                        1,
                        "![Blocked](https://example.com/blocked.png)",
                        false,
                        1_750_000_001_000,
                    ),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Idle,
                    title: "Failed Remote".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    let row_key = pane.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::AssistantMarkdown(md) => Some(md.key.clone()),
                _ => None,
            })
            .expect("assistant row")
    });

    let open_btn_sel: &'static str =
        Box::leak(format!("{row_key}-md-img-0-failed-open-0").into_boxed_str());

    let open_btn_bounds = visual_cx
        .debug_bounds(open_btn_sel)
        .expect("failed remote image must display Open in browser button");

    visual_cx.simulate_click(open_btn_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        opened_urls.lock().as_slice(),
        &[SharedString::from("https://example.com/blocked.png")]
    );

    cx.update(clear_image_cache);
}

#[gpui::test]
fn lightbox_save_image_writes_bytes_and_emits_save_success(cx: &mut TestAppContext) {
    use std::io::Cursor;
    use std::sync::Arc;
    use std::{env, fs, process};

    use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
    use nmd_chat_ui::{
        ImageByteLoader, ImageGalleryItem, ImageLightboxEvent, ImageLightboxRequest,
        ImageLightboxView, ImageSourceRef, LoadedImageBytes,
    };
    use parking_lot::Mutex;

    fn make_png(w: u32, h: u32) -> Vec<u8> {
        let img = RgbaImage::from_pixel(w, h, Rgba([220, 80, 120, 255]));

        let mut out = Cursor::new(Vec::new());

        DynamicImage::ImageRgba8(img)
            .write_to(&mut out, ImageFormat::Png)
            .expect("encode png");

        out.into_inner()
    }

    init_chat_ui_test(cx);

    let png_bytes = Arc::new(make_png(64, 64));
    let png_for_loader = Arc::clone(&png_bytes);

    let loader: ImageByteLoader = Arc::new(move |_source| {
        Ok(LoadedImageBytes {
            bytes: png_for_loader.as_ref().clone(),
            media_type: Some("image/png".to_string()),
            reveal_path: None,
            file_stamp: None,
        })
    });

    let (lightbox, visual_cx) =
        cx.add_window_view(|_window, cx| ImageLightboxView::new(Some(loader), cx));

    let saved_names = Arc::new(Mutex::new(Vec::<SharedString>::new()));
    let saved_sink = Arc::clone(&saved_names);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&lightbox, move |_lb, event, _cx| {
            if let ImageLightboxEvent::SaveSuccess(name) = event {
                saved_sink.lock().push(name.clone());
            }
        })
        .detach();
    });

    lightbox.update(visual_cx, |lb, cx| {
        lb.open_request(
            ImageLightboxRequest {
                images: vec![ImageGalleryItem::from_source(
                    ImageSourceRef::RemoteUrl {
                        url: SharedString::from("https://example.com/preview.png"),
                    },
                    None,
                )],
                initial_index: 0,
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    let save_btn = visual_cx
        .debug_bounds("lightbox-save-image")
        .expect("lightbox toolbar must expose Save image button");

    let save_dir = env::temp_dir().join(format!("nmd-lightbox-save-test-{}", process::id()));

    let _ = fs::remove_dir_all(&save_dir);

    fs::create_dir_all(&save_dir).expect("create temp save dir");

    let target_file = save_dir.join("exported-preview.png");
    let target_for_prompt = target_file.clone();

    visual_cx.simulate_click(save_btn.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.did_prompt_for_new_path(),
        "lightbox Save button must open save path dialog"
    );

    visual_cx.simulate_new_path_selection(move |_dir| Some(target_for_prompt));
    visual_cx.run_until_parked();

    assert_eq!(
        fs::read(&target_file).expect("read saved lightbox image"),
        png_bytes.as_ref().as_slice()
    );
    assert_eq!(
        saved_names.lock().as_slice(),
        &[SharedString::from("exported-preview.png")]
    );

    let _ = fs::remove_dir_all(&save_dir);
}

#[gpui::test]
fn user_bubble_clamps_wrapped_single_paragraph_without_newlines_and_toggles_expand(
    cx: &mut TestAppContext,
) {
    init_chat_ui_test(cx);

    let chat_id = ChatId::from("chat-user-bubble-clamp");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let seven_lines = (1..=7)
        .map(|i| format!("Line {i}"))
        .collect::<Vec<_>>()
        .join("\n");

    let eight_lines = (1..=8)
        .map(|i| format!("Line {i}"))
        .collect::<Vec<_>>()
        .join("\n");

    // Zero newline characters: must wrap across ~12+ visual lines inside the 75% bubble width.
    let single_long_paragraph = "word_segment ".repeat(110).trim().to_string();

    assert!(!single_long_paragraph.contains('\n'));

    let items = vec![
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: "u-seven".into(),
            turn: 1,
            text: seven_lines,
            attachments: Vec::new(),
            references: None,
            created_at_ms: 1_750_000_000_000,
        })),
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: "u-eight".into(),
            turn: 2,
            text: eight_lines,
            attachments: Vec::new(),
            references: None,
            created_at_ms: 1_750_000_001_000,
        })),
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: "u-wrap".into(),
            turn: 3,
            text: single_long_paragraph,
            attachments: Vec::new(),
            references: None,
            created_at_ms: 1_750_000_002_000,
        })),
    ];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: items.len(),
                    total_items: items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "User Bubble Clamp".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    // Initial settled render must schedule zero idle animation frames.
    visual_cx.run_until_parked();

    let initial_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert_eq!(
        initial_frames, 0,
        "initial collapsed user bubbles must not request idle animation frames"
    );

    // 1. Exactly 7 lines: must NOT collapse and must NOT render an expand button.
    let seven_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-seven")
        .expect("7-line user bubble must render");

    assert!(
        visual_cx
            .debug_bounds("user-bubble-expand:user-u-seven")
            .is_none(),
        "7-line user bubble must not show Show more button"
    );
    assert!(
        visual_cx
            .debug_bounds("user-bubble-collapse:user-u-seven")
            .is_none(),
        "7-line user bubble must not show Collapse button"
    );

    // 2. 8 newline-separated lines: must collapse to 7 lines + bottom Show more button.
    let eight_collapsed_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-eight")
        .expect("8-line user bubble must render");

    let eight_expand_btn = visual_cx
        .debug_bounds("user-bubble-expand:user-u-eight")
        .expect("8-line user bubble must render Show more button");

    assert!(
        eight_expand_btn.bottom() <= eight_collapsed_bubble.bottom()
            && eight_expand_btn.top() >= eight_collapsed_bubble.top(),
        "Show more button ({eight_expand_btn:?}) must sit inside 8-line bubble ({eight_collapsed_bubble:?})"
    );

    // 3. Single continuous paragraph with ZERO newlines: must auto-detect >7 wrapped lines.
    let wrap_collapsed_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-wrap")
        .expect("wrapped single-paragraph user bubble must render");

    let wrap_expand_btn = visual_cx
        .debug_bounds("user-bubble-expand:user-u-wrap")
        .expect(
            "single-paragraph user bubble exceeding 7 wrapped lines must show Show more button",
        );

    assert!(
        (f32::from(wrap_collapsed_bubble.size.height)
            - f32::from(eight_collapsed_bubble.size.height))
        .abs()
            <= 2.0,
        "collapsed 7-line height must match regardless of whether overflow came from wrapping ({:?}) or newlines ({:?})",
        wrap_collapsed_bubble.size.height,
        eight_collapsed_bubble.size.height
    );
    assert!(
        wrap_collapsed_bubble.size.height > seven_bubble.size.height,
        "collapsed bubble includes bottom toggle bar height above plain 7-line bubble"
    );

    // 4. Clicking Show more animates smoothly on a critically damped spring and switches button to Collapse.
    visual_cx.simulate_click(wrap_expand_btn.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        pane.read_with(visual_cx, |p, _| p.selected_text().is_empty()),
        "clicking Show more must not start a phantom text selection"
    );
    assert!(
        visual_cx
            .debug_bounds("user-bubble-expand:user-u-wrap")
            .is_none(),
        "Show more button must be replaced by Collapse after expanding"
    );

    // Mid-flight (~45ms): spring schedules animation frames and height lies strictly between collapsed and full.
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(45));

    let mid_expand_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        mid_expand_frames > 0,
        "expanding user bubble must schedule animation frames while transitioning"
    );

    let wrap_mid_expand_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-wrap")
        .expect("mid-expand user bubble bounds");

    // Settle expand spring (~300ms total): reaches full expanded height and stops scheduling frames.
    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();
    }

    let idle_after_expand = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(
        idle_after_expand, 0,
        "settled expanded user bubble must schedule zero idle animation frames"
    );

    let wrap_expanded_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-wrap")
        .expect("expanded user bubble bounds");

    let wrap_collapse_btn = visual_cx
        .debug_bounds("user-bubble-collapse:user-u-wrap")
        .expect("expanded user bubble must switch button to Collapse");

    assert!(
        wrap_mid_expand_bubble.size.height > wrap_collapsed_bubble.size.height
            && wrap_mid_expand_bubble.size.height < wrap_expanded_bubble.size.height,
        "mid-expand height ({:?}) must interpolate smoothly between collapsed ({:?}) and expanded ({:?})",
        wrap_mid_expand_bubble.size.height,
        wrap_collapsed_bubble.size.height,
        wrap_expanded_bubble.size.height
    );
    assert!(
        f32::from(wrap_expanded_bubble.size.height - wrap_collapsed_bubble.size.height) > 60.0,
        "expanding wrapped bubble must substantially increase height: collapsed={:?}, expanded={:?}",
        wrap_collapsed_bubble.size.height,
        wrap_expanded_bubble.size.height
    );

    // 5. Clicking Collapse animates smoothly back to the exact 7-line collapsed height and stops ticking.
    visual_cx.simulate_click(wrap_collapse_btn.center(), Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(35));

    let mid_collapse_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        mid_collapse_frames > 0,
        "collapsing user bubble must schedule animation frames while transitioning"
    );

    let wrap_mid_collapse_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-wrap")
        .expect("mid-collapse user bubble bounds");

    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();
    }

    let idle_after_collapse = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(
        idle_after_collapse, 0,
        "settled re-collapsed user bubble must schedule zero idle animation frames"
    );

    let wrap_recollapsed_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-wrap")
        .expect("re-collapsed user bubble bounds");

    assert!(
        wrap_mid_collapse_bubble.size.height < wrap_expanded_bubble.size.height
            && wrap_mid_collapse_bubble.size.height > wrap_recollapsed_bubble.size.height,
        "mid-collapse height ({:?}) must interpolate smoothly between expanded ({:?}) and collapsed ({:?})",
        wrap_mid_collapse_bubble.size.height,
        wrap_expanded_bubble.size.height,
        wrap_recollapsed_bubble.size.height
    );
    assert!(
        visual_cx
            .debug_bounds("user-bubble-expand:user-u-wrap")
            .is_some(),
        "re-collapsed bubble must restore Show more button"
    );
    assert!(
        (f32::from(wrap_recollapsed_bubble.size.height)
            - f32::from(wrap_collapsed_bubble.size.height))
        .abs()
            <= 1.0,
        "re-collapsed height ({:?}) must match original collapsed height ({:?})",
        wrap_recollapsed_bubble.size.height,
        wrap_collapsed_bubble.size.height
    );
}

#[gpui::test]
fn user_bubble_recomputes_visual_line_clamp_when_width_changes(cx: &mut TestAppContext) {
    init_chat_ui_test(cx);

    let chat_id = ChatId::from("chat-user-bubble-resize");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(chat_id.clone(), "NiuMaDev", ChatWidthPreference::Full, cx)
    });

    // Build a single-paragraph prompt (~5-6 lines wide at 1200px Full, >7 lines at Comfortable).
    let responsive_paragraph = "responsive_token_value ".repeat(26).trim().to_string();

    assert!(!responsive_paragraph.contains('\n'));

    let items = vec![TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: "u-responsive".into(),
        turn: 1,
        text: responsive_paragraph,
        attachments: Vec::new(),
        references: None,
        created_at_ms: 1_750_000_000_000,
    }))];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: items.len(),
                    total_items: items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Responsive Clamp".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    // Resize wide enough that the paragraph fits in <= 7 wrapped visual lines.
    visual_cx.simulate_resize(gpui::size(px(1400.0), px(720.0)));
    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("user-bubble:user-u-responsive")
            .is_some(),
        "responsive bubble must render at wide viewport"
    );
    assert!(
        visual_cx
            .debug_bounds("user-bubble-expand:user-u-responsive")
            .is_none(),
        "wide viewport wrapping <= 7 lines must not show Show more"
    );

    // Narrow the viewport so the exact same text wraps past 7 visual lines.
    visual_cx.simulate_resize(gpui::size(px(560.0), px(720.0)));
    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("user-bubble-expand:user-u-responsive")
            .is_some(),
        "narrow viewport wrapping > 7 lines must automatically collapse and show Show more"
    );

    // Widen back so it fits in <= 7 lines again: button must disappear automatically.
    visual_cx.simulate_resize(gpui::size(px(1400.0), px(720.0)));
    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("user-bubble-expand:user-u-responsive")
            .is_none(),
        "widening back to <= 7 lines must hide Show more automatically"
    );
}

#[gpui::test]
fn user_bubble_collapsed_clips_selection_bounds_and_auto_expands_on_find(cx: &mut TestAppContext) {
    use nmd_i18n::{ResolvedLocale, translate_for};

    init_chat_ui_test(cx);

    // Verify exact zh-CN and en toggle labels.
    assert_eq!(
        translate_for(ResolvedLocale::ZhCn, "chat.show_more").as_ref(),
        "显示更多"
    );
    assert_eq!(
        translate_for(ResolvedLocale::ZhCn, "chat.collapse_content").as_ref(),
        "收起内容"
    );
    assert_eq!(
        translate_for(ResolvedLocale::En, "chat.show_more").as_ref(),
        "Show more"
    );
    assert_eq!(
        translate_for(ResolvedLocale::En, "chat.collapse_content").as_ref(),
        "Show less"
    );

    let chat_id = ChatId::from("chat-user-bubble-find");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let mut lines: Vec<String> = (1..=14).map(|i| format!("User line number {i}")).collect();

    lines[12] = "User line 13 HIDDEN_NEEDLE_LINE_13".to_string();

    let items = vec![TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: "u-find".into(),
        turn: 1,
        text: lines.join("\n"),
        attachments: Vec::new(),
        references: None,
        created_at_ms: 1_750_000_000_000,
    }))];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: items.len(),
                    total_items: items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "User Bubble Find".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    let collapsed_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-find")
        .expect("collapsed user bubble bounds");

    let expand_btn = visual_cx
        .debug_bounds("user-bubble-expand:user-u-find")
        .expect("14-line user bubble must start collapsed");

    let seg_bounds = pane
        .read_with(visual_cx, |p, _| p.segment_bounds(0, 0))
        .expect("collapsed user text segment must register visible bounds");

    assert!(
        seg_bounds.bottom() <= expand_btn.top(),
        "collapsed text selection bounds ({seg_bounds:?}) must stay strictly above Show more button ({expand_btn:?})"
    );

    // Searching for hidden line 13 must match and auto-expand the user bubble.
    pane.update_in(visual_cx, |pane, window, cx| {
        pane.open_find(window, cx);
        pane.set_find_query("HIDDEN_NEEDLE_LINE_13", cx);
    });

    visual_cx.run_until_parked();

    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();
    }

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p.find_match_count()),
        1,
        "Find must locate hidden match inside collapsed user bubble"
    );

    let expanded_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-find")
        .expect("auto-expanded user bubble bounds");

    assert!(
        visual_cx
            .debug_bounds("user-bubble-collapse:user-u-find")
            .is_some(),
        "activating Find match in collapsed user bubble must auto-expand it"
    );
    assert!(
        f32::from(expanded_bubble.size.height - collapsed_bubble.size.height) > 100.0,
        "auto-expanded 14-line bubble ({:?}) must be much taller than collapsed 7-line bubble ({:?})",
        expanded_bubble.size.height,
        collapsed_bubble.size.height
    );
}

#[gpui::test]
fn user_bubble_expand_snaps_immediately_under_reduce_motion(cx: &mut TestAppContext) {
    init_chat_ui_test(cx);

    cx.update(|cx| {
        cx.set_reduce_motion(true);
    });

    let chat_id = ChatId::from("chat-user-bubble-reduce-motion");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let long_text = (1..=14)
        .map(|i| format!("Reduce motion line {i}"))
        .collect::<Vec<_>>()
        .join("\n");

    let items = vec![TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: "u-rm".into(),
        turn: 1,
        text: long_text,
        attachments: Vec::new(),
        references: None,
        created_at_ms: 1_750_000_000_000,
    }))];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: items.len(),
                    total_items: items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Reduce Motion".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let collapsed_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-rm")
        .expect("collapsed bubble bounds");

    let expand_btn = visual_cx
        .debug_bounds("user-bubble-expand:user-u-rm")
        .expect("expand button bounds");

    visual_cx.simulate_click(expand_btn.center(), Modifiers::none());
    visual_cx.run_until_parked();

    // Under reduce_motion, expanding must reach full height immediately with zero animation frames.
    let pending_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(
        pending_frames, 0,
        "reduce_motion must skip animation frames when expanding user bubble"
    );

    let expanded_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-rm")
        .expect("immediately expanded bubble bounds");

    assert!(
        f32::from(expanded_bubble.size.height - collapsed_bubble.size.height) > 100.0,
        "reduce_motion must snap straight to full expanded height: collapsed={:?}, expanded={:?}",
        collapsed_bubble.size.height,
        expanded_bubble.size.height
    );
}

#[gpui::test]
fn user_bubble_keeps_stable_width_across_expand_and_collapse(cx: &mut TestAppContext) {
    init_chat_ui_test(cx);

    let chat_id = ChatId::from("chat-user-bubble-stable-width");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(chat_id.clone(), "NiuMaDev", ChatWidthPreference::Full, cx)
    });

    // Wide viewport so the hidden diagnostic line (~500px) fits without hitting the 75% cap.
    visual_cx.simulate_resize(gpui::size(px(1400.0), px(900.0)));

    let diagnostic_msg = [
        "error: methods `config` and `set_coalesce_ms` are never used",
        "   --> crates\\chat\\src\\view_publisher.rs:155:12",
        "    |",
        " 70 | impl ViewPublisher {",
        "    | ------------------",
        "...",
        "155 |     pub fn config(&self) -> ViewPublisherConfig {",
        "    |            ^^^^^^",
        "...",
        "159 |     pub fn set_coalesce_ms(&mut self, coalesce_ms: u64) {",
        "    |            ^^^^^^^^^^^^^^^",
        "    |",
        "    = note: `-D dead-code` implied by `-D warnings`",
        "    = help: to override `-D warnings` add `#[expect(dead_code)]` or `#[allow(dead_code)]`",
        "",
        "error: could not compile `nmd_chat` (lib) due to 1 previous error",
    ]
    .join("\n");

    let narrow_msg = (1..=10)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join("\n");

    // > 4 KB remaining text so the large-paste candidate probing branch is exercised.
    let mut large_paste_lines: Vec<String> =
        (1..=260).map(|i| format!("log line {i:03} ok")).collect();

    large_paste_lines[240] =
        "deep hidden line 241 with a noticeably longer diagnostic payload than lines 1..7"
            .to_string();

    let large_paste_msg = large_paste_lines.join("\n");

    assert!(large_paste_msg.len() > 4096);

    let items = vec![
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: "u-diag".into(),
            turn: 1,
            text: diagnostic_msg,
            attachments: Vec::new(),
            references: None,
            created_at_ms: 1_750_000_000_000,
        })),
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: "u-narrow".into(),
            turn: 2,
            text: narrow_msg,
            attachments: Vec::new(),
            references: None,
            created_at_ms: 1_750_000_001_000,
        })),
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: "u-large".into(),
            turn: 3,
            text: large_paste_msg,
            attachments: Vec::new(),
            references: None,
            created_at_ms: 1_750_000_002_000,
        })),
    ];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: items.len(),
                    total_items: items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Stable Bubble Width".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    // 1. Multi-paragraph diagnostic: hidden line 14 is wider than lines 1..7, yet narrower than 75%.
    let diag_collapsed = visual_cx
        .debug_bounds("user-bubble:user-u-diag")
        .expect("collapsed diagnostic bubble bounds");

    let diag_expand_btn = visual_cx
        .debug_bounds("user-bubble-expand:user-u-diag")
        .expect("diagnostic bubble must start collapsed");

    assert!(
        f32::from(diag_collapsed.size.width) < 1400.0 * 0.70,
        "diagnostic bubble ({:?}) should stay fit-content narrower than the 75% max width",
        diag_collapsed.size.width
    );

    visual_cx.simulate_click(diag_expand_btn.center(), Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(45));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    let diag_mid_expand = visual_cx
        .debug_bounds("user-bubble:user-u-diag")
        .expect("mid-expand diagnostic bubble bounds");

    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();
    }

    let diag_expanded = visual_cx
        .debug_bounds("user-bubble:user-u-diag")
        .expect("expanded diagnostic bubble bounds");

    let diag_collapse_btn = visual_cx
        .debug_bounds("user-bubble-collapse:user-u-diag")
        .expect("expanded diagnostic bubble must show collapse button");

    assert!(
        diag_expanded.size.height > diag_collapsed.size.height + px(40.0),
        "expanding diagnostic bubble must increase height"
    );
    assert!(
        (f32::from(diag_collapsed.size.width) - f32::from(diag_mid_expand.size.width)).abs() <= 0.5
            && (f32::from(diag_collapsed.size.width) - f32::from(diag_expanded.size.width)).abs()
                <= 0.5,
        "diagnostic bubble width must stay constant across expand: collapsed={:?}, mid={:?}, expanded={:?}",
        diag_collapsed.size.width,
        diag_mid_expand.size.width,
        diag_expanded.size.width
    );
    assert!(
        (f32::from(diag_collapsed.origin.x) - f32::from(diag_expanded.origin.x)).abs() <= 0.5,
        "diagnostic bubble left edge must not shift on expand: collapsed={:?}, expanded={:?}",
        diag_collapsed.origin.x,
        diag_expanded.origin.x
    );

    // Collapse back and ensure width stays frozen during and after settling.
    visual_cx.simulate_click(diag_collapse_btn.center(), Modifiers::none());
    visual_cx.run_until_parked();

    for _ in 0..9 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();
    }

    let diag_recollapsed = visual_cx
        .debug_bounds("user-bubble:user-u-diag")
        .expect("re-collapsed diagnostic bubble bounds");

    assert!(
        (f32::from(diag_recollapsed.size.width) - f32::from(diag_collapsed.size.width)).abs()
            <= 0.5,
        "diagnostic bubble width must stay constant after collapse: collapsed={:?}, recollapsed={:?}",
        diag_collapsed.size.width,
        diag_recollapsed.size.width
    );

    // 2. Narrow 10-line message: toggle label switch ("Show more" / "Show less") must not shift width.
    let narrow_collapsed = visual_cx
        .debug_bounds("user-bubble:user-u-narrow")
        .expect("collapsed narrow bubble bounds");

    let narrow_expand_btn = visual_cx
        .debug_bounds("user-bubble-expand:user-u-narrow")
        .expect("narrow 10-line bubble must start collapsed");

    assert!(
        f32::from(narrow_collapsed.size.width) < f32::from(diag_collapsed.size.width) * 0.5,
        "narrow 10-line bubble ({:?}) must stay compact compared to diagnostic bubble ({:?})",
        narrow_collapsed.size.width,
        diag_collapsed.size.width
    );

    visual_cx.simulate_click(narrow_expand_btn.center(), Modifiers::none());
    visual_cx.run_until_parked();

    for _ in 0..9 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();
    }

    let narrow_expanded = visual_cx
        .debug_bounds("user-bubble:user-u-narrow")
        .expect("expanded narrow bubble bounds");

    assert!(
        (f32::from(narrow_collapsed.size.width) - f32::from(narrow_expanded.size.width)).abs()
            <= 0.5,
        "narrow bubble width must not change between Show more and Show less: collapsed={:?}, expanded={:?}",
        narrow_collapsed.size.width,
        narrow_expanded.size.width
    );

    // 3. Large pasted message (> 4 KB) with a wide line buried at line 241.
    let large_collapsed = visual_cx
        .debug_bounds("user-bubble:user-u-large")
        .expect("collapsed large-paste bubble bounds");

    let large_expand_btn = visual_cx
        .debug_bounds("user-bubble-expand:user-u-large")
        .expect("large-paste bubble must start collapsed");

    visual_cx.simulate_click(large_expand_btn.center(), Modifiers::none());
    visual_cx.run_until_parked();

    for _ in 0..9 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();
    }

    let large_expanded = visual_cx
        .debug_bounds("user-bubble:user-u-large")
        .expect("expanded large-paste bubble bounds");

    assert!(
        (f32::from(large_collapsed.size.width) - f32::from(large_expanded.size.width)).abs() <= 0.5,
        "large-paste bubble width must stay constant across expand: collapsed={:?}, expanded={:?}",
        large_collapsed.size.width,
        large_expanded.size.width
    );
}

#[gpui::test]
fn markdown_table_column_drag_resize_scroll_overflow_and_double_click_reset(
    cx: &mut TestAppContext,
) {
    use gpui::{MouseButton, MouseDownEvent, MouseExitEvent, MouseUpEvent};
    use nmd_chat_ui::TABLE_RESIZE_MIN_COL_WIDTH;

    init_chat_ui_test(cx);

    let chat_id = ChatId::from("chat-table-col-resize");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let md = concat!(
        "| # | Feature Description | Implementation Notes |\n",
        "| ---: | --- | --- |\n",
        "| 1 | Interactive column resizing lets readers widen long descriptions or narrow short columns on demand without reflow jitter | Keeps horizontal scroll synergy active |\n",
        "| 2 | Double clicking any column boundary quickly restores default automatic column sizing | Preserves text selection isolation |"
    );

    let items = vec![assistant_item("a-resize", 1, md, false, 1_000)];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: items.len(),
                    total_items: items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Table Resize".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    const TABLE_KEY: &str = "assistant-a-resize-table-0";
    const COL0_KEY: &str = "assistant-a-resize-table-0-col-0";
    const COL1_KEY: &str = "assistant-a-resize-table-0-col-1";
    const COL2_KEY: &str = "assistant-a-resize-table-0-col-2";
    const SCROLL_KEY: &str = "assistant-a-resize-table-0-scroll";

    let col0_initial = visual_cx
        .debug_bounds(COL0_KEY)
        .expect("col 0 initial bounds");

    let col1_initial = visual_cx
        .debug_bounds(COL1_KEY)
        .expect("col 1 initial bounds");

    let table_card_initial = visual_cx
        .debug_bounds(TABLE_KEY)
        .expect("table card initial bounds");

    // 1. Drag divider 1 from the body row region (below the header) rightward by +260px.
    let body_divider_y = col1_initial.bottom() + px(18.0);
    let drag_start = point(col1_initial.right(), body_divider_y);
    let drag_mid = point(col1_initial.right() + px(130.0), body_divider_y);
    let drag_end = point(col1_initial.right() + px(260.0), body_divider_y);

    visual_cx.simulate_mouse_move(drag_start, None, Modifiers::none());
    visual_cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(drag_mid, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let col0_after_widen = visual_cx
        .debug_bounds(COL0_KEY)
        .expect("col 0 bounds after widen");

    let col1_after_widen = visual_cx
        .debug_bounds(COL1_KEY)
        .expect("col 1 bounds after widen");

    let col2_after_widen = visual_cx
        .debug_bounds(COL2_KEY)
        .expect("col 2 bounds after widen");

    let scroll_after_widen = visual_cx
        .debug_bounds(SCROLL_KEY)
        .expect("table scroll bounds after widen");

    assert!(
        (f32::from(col1_after_widen.size.width) - (f32::from(col1_initial.size.width) + 260.0))
            .abs()
            <= 2.0,
        "dragging divider 1 by +260px must widen col 1 1:1 with zero initial jump (initial={}, after={})",
        f32::from(col1_initial.size.width),
        f32::from(col1_after_widen.size.width)
    );
    assert!(
        (f32::from(col0_after_widen.size.width) - f32::from(col0_initial.size.width)).abs() <= 1.0,
        "column to the left of dragged divider must not drift (initial={}, after={})",
        f32::from(col0_initial.size.width),
        f32::from(col0_after_widen.size.width)
    );
    assert!(
        f32::from(col2_after_widen.right()) > f32::from(scroll_after_widen.right()) + 100.0,
        "widening column past container width must overflow HorizontalScrollArea (col2_right={} vs viewport_right={})",
        f32::from(col2_after_widen.right()),
        f32::from(scroll_after_widen.right())
    );
    assert!(
        pane.read_with(visual_cx, |p, _| p.selected_text().is_empty()),
        "dragging table column divider must never trigger ChatView text selection"
    );

    // Clicking the horizontal scrollbar track scrolls the widened table right, then back left.
    let track_right = point(
        scroll_after_widen.right() - px(16.0),
        scroll_after_widen.bottom() - px(6.0),
    );

    visual_cx.simulate_mouse_down(track_right, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(track_right, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let col1_scrolled_right = visual_cx
        .debug_bounds(COL1_KEY)
        .expect("col 1 bounds while scrolled right");

    assert!(
        f32::from(col1_scrolled_right.origin.x) < f32::from(col1_after_widen.origin.x) - 40.0,
        "clicking horizontal scrollbar track must scroll widened table right (before={}, after={})",
        f32::from(col1_after_widen.origin.x),
        f32::from(col1_scrolled_right.origin.x)
    );

    let track_left = point(
        scroll_after_widen.left() + px(16.0),
        scroll_after_widen.bottom() - px(6.0),
    );

    visual_cx.simulate_mouse_down(track_left, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(track_left, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    // 2. Drag divider 1 far left to verify the 48px minimum column width clamp and row remeasure.
    let col1_before_narrow = visual_cx
        .debug_bounds(COL1_KEY)
        .expect("col 1 bounds before narrow");

    let narrow_start = point(col1_before_narrow.right(), col1_before_narrow.center().y);

    let narrow_end = point(
        col1_before_narrow.right() - px(700.0),
        col1_before_narrow.center().y,
    );

    visual_cx.simulate_mouse_down(narrow_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(narrow_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(narrow_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let col1_narrow = visual_cx
        .debug_bounds(COL1_KEY)
        .expect("col 1 bounds after narrow");

    let table_card_narrow = visual_cx
        .debug_bounds(TABLE_KEY)
        .expect("table card bounds after narrow");

    assert!(
        (f32::from(col1_narrow.size.width) - TABLE_RESIZE_MIN_COL_WIDTH).abs() <= 1.0,
        "narrowing col 1 must clamp cleanly at {}px, got {}",
        TABLE_RESIZE_MIN_COL_WIDTH,
        f32::from(col1_narrow.size.width)
    );
    assert!(
        f32::from(table_card_narrow.size.height) > f32::from(table_card_initial.size.height) + 20.0,
        "narrowing a prose column must remeasure table row taller for wrapped lines (initial={}, narrow={})",
        f32::from(table_card_initial.size.height),
        f32::from(table_card_narrow.size.height)
    );
    assert!(
        pane.read_with(visual_cx, |p, _| p.selected_text().is_empty()),
        "narrowing table column must not trigger text selection"
    );

    // 3. Double-clicking divider 1 (at a visible Y even when the tall wrapped header scrolled
    // above the viewport) resets the table back to default automatic column widths without
    // triggering ChatView's double-click word selection.
    let visible_reset_y = col1_narrow
        .center()
        .y
        .max(px(40.0))
        .min(table_card_narrow.bottom() - px(24.0));

    let reset_pos = point(col1_narrow.right(), visible_reset_y);

    visual_cx.simulate_event(MouseDownEvent {
        button: MouseButton::Left,
        position: reset_pos,
        modifiers: Modifiers::none(),
        click_count: 2,
        first_mouse: false,
    });

    visual_cx.simulate_event(MouseUpEvent {
        button: MouseButton::Left,
        position: reset_pos,
        modifiers: Modifiers::none(),
        click_count: 2,
    });

    visual_cx.run_until_parked();

    let col1_reset = visual_cx
        .debug_bounds(COL1_KEY)
        .expect("col 1 bounds after double-click reset");

    assert!(
        (f32::from(col1_reset.size.width) - f32::from(col1_initial.size.width)).abs() <= 2.0,
        "double-clicking the only resized column divider must restore default auto width (initial={}, reset={})",
        f32::from(col1_initial.size.width),
        f32::from(col1_reset.size.width)
    );
    assert!(
        pane.read_with(visual_cx, |p, _| p.selected_text().is_empty()),
        "double-clicking a table column divider must never trigger word selection"
    );

    // 4. Releasing mouse outside the window (MouseMove with pressed_button = None) ends drag cleanly,
    // and settled hover/exit incurs zero idle redraws.
    let stray_start = point(col1_reset.right(), col1_reset.center().y);

    visual_cx.simulate_mouse_down(stray_start, MouseButton::Left, Modifiers::none());

    visual_cx.simulate_mouse_move(
        point(stray_start.x + px(40.0), stray_start.y),
        Some(MouseButton::Left),
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_move(
        point(stray_start.x + px(120.0), stray_start.y),
        None,
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_move(
        point(stray_start.x + px(220.0), stray_start.y),
        None,
        Modifiers::none(),
    );

    visual_cx.simulate_event(MouseExitEvent {
        position: point(px(-10.0), px(-10.0)),
        pressed_button: None,
        modifiers: Modifiers::none(),
    });

    visual_cx.run_until_parked();

    let col1_after_released_move = visual_cx
        .debug_bounds(COL1_KEY)
        .expect("col 1 bounds after released move");

    assert!(
        (f32::from(col1_after_released_move.size.width)
            - (f32::from(col1_reset.size.width) + 40.0))
            .abs()
            <= 2.0,
        "MouseMove with released left button must end drag instead of continuing to resize (expected ~{}, got {})",
        f32::from(col1_reset.size.width) + 40.0,
        f32::from(col1_after_released_move.size.width)
    );

    let settled_renders = pane.read_with(visual_cx, |p, _| p.render_count());

    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p.render_count()),
        settled_renders,
        "settled table after column resize and mouse exit must incur zero idle redraws"
    );
}

#[gpui::test]
fn markdown_table_column_resize_persists_across_virtualized_scroll_and_single_col_reset(
    cx: &mut TestAppContext,
) {
    use gpui::{MouseButton, MouseDownEvent, MouseUpEvent};

    init_chat_ui_test(cx);

    cx.update(|cx| {
        cx.set_reduce_motion(true);
    });

    let chat_id = ChatId::from("chat-table-resize-scroll-persist");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let table_md = concat!(
        "| ID | Summary | Details |\n",
        "| ---: | --- | --- |\n",
        "| 1 | Short summary column | Extra details column for scroll persistence check |"
    );

    let mut items = vec![assistant_item("a-top-table", 1, table_md, false, 1_000)];

    for idx in 2..=36u32 {
        let body = format!(
            "Turn {idx} filler paragraph line 1.\n\nTurn {idx} filler paragraph line 2 with enough vertical height to push turn 1 well outside the virtualized list overdraw."
        );

        items.push(assistant_item(
            &format!("a-fill-{idx}"),
            idx,
            &body,
            false,
            1_000 + u64::from(idx) * 10,
        ));
    }

    let total_items = items.len();

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: total_items,
                    total_items,
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Table Scroll Persistence".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );

        pane.scroll_to_top(cx);
    });

    visual_cx.run_until_parked();

    const TABLE_KEY: &str = "assistant-a-top-table-table-0";
    const COL0_KEY: &str = "assistant-a-top-table-table-0-col-0";
    const COL1_KEY: &str = "assistant-a-top-table-table-0-col-1";

    let col0_initial = visual_cx
        .debug_bounds(COL0_KEY)
        .expect("top table col 0 must be mounted");

    let col1_initial = visual_cx
        .debug_bounds(COL1_KEY)
        .expect("top table col 1 must be mounted");

    // Resize both column 0 (+60px) and column 1 (+80px).
    let d0_start = point(col0_initial.right(), col0_initial.center().y);
    let d0_end = point(col0_initial.right() + px(60.0), col0_initial.center().y);

    visual_cx.simulate_mouse_down(d0_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(d0_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(d0_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let col1_mid = visual_cx
        .debug_bounds(COL1_KEY)
        .expect("col 1 bounds after resizing col 0");

    let d1_start = point(col1_mid.right(), col1_mid.center().y);
    let d1_end = point(col1_mid.right() + px(80.0), col1_mid.center().y);

    visual_cx.simulate_mouse_down(d1_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(d1_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(d1_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let col0_resized = visual_cx
        .debug_bounds(COL0_KEY)
        .expect("col 0 resized bounds");

    let col1_resized = visual_cx
        .debug_bounds(COL1_KEY)
        .expect("col 1 resized bounds");

    assert!(
        (f32::from(col0_resized.size.width) - (f32::from(col0_initial.size.width) + 60.0)).abs()
            <= 2.0
    );
    assert!(
        (f32::from(col1_resized.size.width) - (f32::from(col1_mid.size.width) + 80.0)).abs() <= 2.0
    );

    // Scroll all the way to the bottom so turn 1 is evicted from the virtualized list viewport.
    pane.update(visual_cx, |pane, cx| {
        pane.scroll_to_bottom(cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds(TABLE_KEY).is_none(),
        "top table must be evicted from virtualized list when scrolled to bottom"
    );

    // Scroll back to the top and confirm both resized column widths survived eviction.
    pane.update(visual_cx, |pane, cx| {
        pane.scroll_to_top(cx);
    });

    visual_cx.run_until_parked();

    let col0_returned = visual_cx
        .debug_bounds(COL0_KEY)
        .expect("col 0 bounds after scrolling back to top");

    let col1_returned = visual_cx
        .debug_bounds(COL1_KEY)
        .expect("col 1 bounds after scrolling back to top");

    assert!(
        (f32::from(col0_returned.size.width) - f32::from(col0_resized.size.width)).abs() <= 1.0,
        "col 0 custom width must persist across virtualized scroll eviction"
    );
    assert!(
        (f32::from(col1_returned.size.width) - f32::from(col1_resized.size.width)).abs() <= 1.0,
        "col 1 custom width must persist across virtualized scroll eviction"
    );

    // Double-click divider 1 only: col 1 resets while col 0 keeps its custom width.
    let reset_d1 = point(col1_returned.right(), col1_returned.center().y);

    visual_cx.simulate_event(MouseDownEvent {
        button: MouseButton::Left,
        position: reset_d1,
        modifiers: Modifiers::none(),
        click_count: 2,
        first_mouse: false,
    });

    visual_cx.simulate_event(MouseUpEvent {
        button: MouseButton::Left,
        position: reset_d1,
        modifiers: Modifiers::none(),
        click_count: 2,
    });

    visual_cx.run_until_parked();

    let col0_after_d1_reset = visual_cx
        .debug_bounds(COL0_KEY)
        .expect("col 0 after resetting col 1");

    let col1_after_d1_reset = visual_cx
        .debug_bounds(COL1_KEY)
        .expect("col 1 after resetting col 1");

    assert!(
        (f32::from(col0_after_d1_reset.size.width) - f32::from(col0_resized.size.width)).abs()
            <= 1.0,
        "resetting col 1 must keep col 0's customized width"
    );
    assert!(
        f32::from(col1_after_d1_reset.size.width) < f32::from(col1_resized.size.width) - 50.0,
        "resetting col 1 must shrink it back to its default estimated width (resized={}, reset={})",
        f32::from(col1_resized.size.width),
        f32::from(col1_after_d1_reset.size.width)
    );

    // Double-click divider 0 (the last remaining customized column): entire table restores auto-flex.
    let reset_d0 = point(col0_after_d1_reset.right(), col0_after_d1_reset.center().y);

    visual_cx.simulate_event(MouseDownEvent {
        button: MouseButton::Left,
        position: reset_d0,
        modifiers: Modifiers::none(),
        click_count: 2,
        first_mouse: false,
    });

    visual_cx.simulate_event(MouseUpEvent {
        button: MouseButton::Left,
        position: reset_d0,
        modifiers: Modifiers::none(),
        click_count: 2,
    });

    visual_cx.run_until_parked();

    let col0_final = visual_cx
        .debug_bounds(COL0_KEY)
        .expect("col 0 after resetting all columns");

    let col1_final = visual_cx
        .debug_bounds(COL1_KEY)
        .expect("col 1 after resetting all columns");

    assert!(
        (f32::from(col0_final.size.width) - f32::from(col0_initial.size.width)).abs() <= 2.0,
        "resetting last customized column must restore col 0 auto width (initial={}, final={})",
        f32::from(col0_initial.size.width),
        f32::from(col0_final.size.width)
    );
    assert!(
        (f32::from(col1_final.size.width) - f32::from(col1_initial.size.width)).abs() <= 2.0,
        "resetting last customized column must restore col 1 auto-flex width (initial={}, final={})",
        f32::from(col1_initial.size.width),
        f32::from(col1_final.size.width)
    );
}

#[gpui::test]
async fn drag_selection_snaps_to_nearest_char_boundary_while_links_and_double_click_keep_char_hit_test(
    cx: &mut TestAppContext,
) {
    use gpui::{MouseButton, MouseDownEvent, MouseUpEvent};

    let (chat_id, pane, visual_cx) =
        mount_chat_view(cx, "chat-closest-boundary-selection", "NiuMaDev");

    let md = concat!(
        "ABCD\n\n",
        "你好世界\n\n",
        "foo bar [docs](https://zed.dev) end\n\n",
        "Read [mathlink](https://example.com) with $x + 1$"
    );

    let items = vec![
        user_item("u1", 1, "Check selection", 1_000),
        assistant_item("a1", 1, md, false, 1_500),
    ];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: items.len(),
                    total_items: items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let drag_and_read = |visual_cx: &mut VisualTestContext,
                         start: gpui::Point<gpui::Pixels>,
                         end: gpui::Point<gpui::Pixels>| {
        visual_cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        visual_cx.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::none());
        visual_cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
        visual_cx.run_until_parked();

        pane.read_with(visual_cx, |p, _| p.selected_text())
    };

    // 1. ASCII paragraph "ABCD" (row 1, segment 0): symmetric midpoint snapping + final char left half.
    let char_a = pane
        .read_with(visual_cx, |p, _| p.segment_range_bounds(1, 0, 0..1))
        .expect("char A bounds");

    let char_b = pane
        .read_with(visual_cx, |p, _| p.segment_range_bounds(1, 0, 1..2))
        .expect("char B bounds");

    let char_d = pane
        .read_with(visual_cx, |p, _| p.segment_range_bounds(1, 0, 3..4))
        .expect("char D bounds");

    let a_left = point(char_a.left() + char_a.size.width * 0.15, char_a.center().y);
    let a_right = point(char_a.left() + char_a.size.width * 0.85, char_a.center().y);
    let b_left = point(char_b.left() + char_b.size.width * 0.1, char_b.center().y);
    let b_right = point(char_b.left() + char_b.size.width * 0.9, char_b.center().y);
    let d_left = point(char_d.left() + char_d.size.width * 0.15, char_d.center().y);
    let d_right = point(char_d.left() + char_d.size.width * 0.85, char_d.center().y);

    // Starting on the right edge of 'A' and ending on the right edge of 'D' selects "BCD" (not "ABC").
    assert_eq!(drag_and_read(visual_cx, a_right, d_right), "BCD");
    // Reverse drag (right-to-left) between the exact same two points is symmetric.
    assert_eq!(drag_and_read(visual_cx, d_right, a_right), "BCD");
    // Ending on the left half of the final character 'D' must not prematurely swallow 'D'.
    assert_eq!(drag_and_read(visual_cx, a_left, d_left), "ABC");
    // Dragging across a single character selects that character cleanly.
    assert_eq!(drag_and_read(visual_cx, b_left, b_right), "B");

    // 2. CJK paragraph "你好世界" (row 1, segment 1): multi-byte UTF-8 midpoint symmetry + final char.
    let cjk_0 = pane
        .read_with(visual_cx, |p, _| p.segment_range_bounds(1, 1, 0..3))
        .expect("你 bounds");

    let cjk_3 = pane
        .read_with(visual_cx, |p, _| p.segment_range_bounds(1, 1, 9..12))
        .expect("界 bounds");

    let cjk_0_left = point(cjk_0.left() + cjk_0.size.width * 0.15, cjk_0.center().y);
    let cjk_0_right = point(cjk_0.left() + cjk_0.size.width * 0.85, cjk_0.center().y);
    let cjk_3_left = point(cjk_3.left() + cjk_3.size.width * 0.15, cjk_3.center().y);
    let cjk_3_right = point(cjk_3.left() + cjk_3.size.width * 0.85, cjk_3.center().y);

    assert_eq!(drag_and_read(visual_cx, cjk_0_right, cjk_3_right), "好世界");
    assert_eq!(drag_and_read(visual_cx, cjk_3_right, cjk_0_right), "好世界");
    assert_eq!(drag_and_read(visual_cx, cjk_0_left, cjk_3_left), "你好世");

    // 3. Double-clicking the right half of the last char 'o' in "foo" still selects "foo" (not " ").
    let foo_last_o = pane
        .read_with(visual_cx, |p, _| p.segment_range_bounds(1, 2, 2..3))
        .expect("last 'o' of foo bounds");

    let foo_o_right = point(
        foo_last_o.left() + foo_last_o.size.width * 0.85,
        foo_last_o.center().y,
    );

    visual_cx.simulate_event(MouseDownEvent {
        button: MouseButton::Left,
        position: foo_o_right,
        modifiers: Modifiers::none(),
        click_count: 2,
        first_mouse: false,
    });

    visual_cx.simulate_event(MouseUpEvent {
        button: MouseButton::Left,
        position: foo_o_right,
        modifiers: Modifiers::none(),
        click_count: 2,
    });

    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p.selected_text()),
        "foo",
        "double-clicking right half of last letter of a word must still select the word"
    );

    // 4. Clicking the right half of the last char 's' in "[docs]" still hits the link.
    let docs_last_s = pane
        .read_with(visual_cx, |p, _| p.segment_range_bounds(1, 2, 11..12))
        .expect("last 's' of docs link bounds");

    let docs_s_right = point(
        docs_last_s.left() + docs_last_s.size.width * 0.85,
        docs_last_s.center().y,
    );

    visual_cx.simulate_click(docs_s_right, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("transcript-link-menu").is_some(),
        "clicking right half of the last char of a Markdown link must open LinkMenu"
    );

    // 5. Inline-math paragraph (row 1, segment 3): double-click and link clicks keep character hit-testing.
    // Text is "Read mathlink with x + 1".
    let read_last_d = pane
        .read_with(visual_cx, |p, _| p.segment_range_bounds(1, 3, 3..4))
        .expect("last 'd' of Read in inline-math paragraph");

    let read_d_right = point(
        read_last_d.left() + read_last_d.size.width * 0.85,
        read_last_d.center().y,
    );

    visual_cx.simulate_event(MouseDownEvent {
        button: MouseButton::Left,
        position: read_d_right,
        modifiers: Modifiers::none(),
        click_count: 2,
        first_mouse: false,
    });

    visual_cx.simulate_event(MouseUpEvent {
        button: MouseButton::Left,
        position: read_d_right,
        modifiers: Modifiers::none(),
        click_count: 2,
    });

    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p.selected_text()),
        "Read",
        "double-clicking right half of word end in inline-math paragraph must select the word"
    );

    let mathlink_last_k = pane
        .read_with(visual_cx, |p, _| p.segment_range_bounds(1, 3, 12..13))
        .expect("last 'k' of mathlink in inline-math paragraph");

    let mathlink_k_right = point(
        mathlink_last_k.left() + mathlink_last_k.size.width * 0.85,
        mathlink_last_k.center().y,
    );

    visual_cx.simulate_click(mathlink_k_right, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("transcript-link-menu").is_some(),
        "clicking right half of link end in inline-math paragraph must open LinkMenu"
    );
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

#[gpui::test]
async fn html_previews_do_not_load_webview_until_manual_click_and_release_on_close(
    cx: &mut TestAppContext,
) {
    let (chat_id, pane, visual_cx) = mount_chat_view(cx, "chat-html-manual", "NiuMaDev");

    // Configuring startup host hooks must never initialize the WebView runtime.
    visual_cx.update(|_window, cx| {
        configure_html_webview_host(Some(Duration::from_secs(60)), None, None, cx);

        assert_eq!(active_html_webview_count(cx), 0);
        assert!(!is_html_webview_runtime_alive(cx));
    });

    const RENDER_ID_HEX: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

    const TOOL_PREVIEW_SELECTOR: &str =
        "work-1-t1-html-dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd-preview";

    let render_id = HtmlRenderId::from(RENDER_ID_HEX);

    let items = vec![
        user_item("u1", 1, "Show me a dashboard and an HTML snippet", 1000),
        html_tool_item(
            "t1",
            1,
            ToolCallStatus::Completed,
            "html_render",
            Some(HtmlRenderRef {
                render_id: render_id.clone(),
                title: "KPI Dashboard".to_string(),
                height: 360,
                byte_length: 1024,
            }),
            None,
            1100,
        ),
        assistant_item(
            "a1",
            1,
            "Here is an inline HTML snippet:\n\n```html\n<div class=\"card\">Hello</div>\n```",
            false,
            1300,
        ),
    ];

    pane.update(visual_cx, |pane, cx| {
        pane.set_html_loader(Arc::new(move |id| {
            if id == &render_id {
                Ok("<!doctype html><html><body><h1>KPI</h1></body></html>".to_string())
            } else {
                Err("missing".to_string())
            }
        }));

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: items.len(),
                    total_items: items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Idle,
                    title: "HTML Manual Preview".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    // 1. Default state: zero WebView instances and zero runtime initialization.
    visual_cx.update(|_window, cx| {
        assert_eq!(
            active_html_webview_count(cx),
            0,
            "HTML frames must not auto-load before manual user click"
        );
        assert!(
            !is_html_webview_runtime_alive(cx),
            "WebView runtime must stay unloaded until manually requested"
        );
    });

    // 2. Both trigger surfaces render their manual preview controls.
    let md_preview_tab_bounds = visual_cx
        .debug_bounds("assistant-a1-md-html-preview-tab-1")
        .expect("closed ```html block must show manual Preview tab");

    assert!(
        visual_cx.debug_bounds(TOOL_PREVIEW_SELECTOR).is_some(),
        "tool html_render card must render manual Preview button"
    );

    // 3. Clicking the manual Preview tab opens one managed preview slot.
    visual_cx.simulate_click(md_preview_tab_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx.update(|_window, cx| {
        assert_eq!(
            active_html_webview_count(cx),
            1,
            "manual Preview click must register the markdown HTML preview frame"
        );
    });

    // Re-query bounds after the assistant row remeasured, then click the tool html_render Preview button.
    let tool_preview_btn_bounds = visual_cx
        .debug_bounds(TOOL_PREVIEW_SELECTOR)
        .expect("tool html_render Preview button stays visible after markdown preview expands");

    visual_cx.simulate_click(tool_preview_btn_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx.update(|_window, cx| {
        assert_eq!(
            active_html_webview_count(cx),
            2,
            "manual Preview click on tool card must register the second preview frame"
        );
    });

    // 4. Closing the chat tab immediately tears down all previews belonging to that chat.
    visual_cx.update(|_window, cx| {
        release_chat_html_previews(&chat_id, cx);

        assert_eq!(
            active_html_webview_count(cx),
            0,
            "closing the chat tab must immediately release its HTML previews"
        );
    });
}
