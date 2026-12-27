//! Unit tests for chat protocol types, outline previews, question folding, and HTML render parsing.

use super::{PlanStep, PlanStepStatus, SlashCommand, SlashCommandType, has_active_plan};

#[test]
fn slash_command_serde_roundtrip_and_legacy_defaults() {
    let legacy: SlashCommand =
        serde_json::from_str(r#"{"name":"compact","description":"Summarize conversation"}"#)
            .expect("deserialize legacy slash command");
    assert_eq!(legacy.name, "compact");
    assert_eq!(legacy.description, "Summarize conversation");
    assert_eq!(legacy.command_type, SlashCommandType::Command);
    assert_eq!(legacy.argument_hint, None);
    assert_eq!(legacy.path, None);

    let skill = SlashCommand::skill(
        "review-pr",
        "Review pull request",
        Some("/skills/review-pr/SKILL.md".to_string()),
    )
    .with_argument_hint(Some("<pr-number>".to_string()));
    let encoded = serde_json::to_value(&skill).expect("serialize skill");
    assert_eq!(encoded["commandType"], "skill");
    assert_eq!(encoded["argumentHint"], "<pr-number>");
    assert_eq!(encoded["path"], "/skills/review-pr/SKILL.md");

    let decoded: SlashCommand =
        serde_json::from_value(encoded).expect("deserialize skill roundtrip");
    assert_eq!(decoded, skill);
}

#[test]
fn has_active_plan_hides_empty_and_all_completed_plans() {
    assert!(!has_active_plan(&[]));

    let all_completed = vec![
        PlanStep {
            content: "Step 1".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        },
        PlanStep {
            content: "Step 2".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        },
    ];
    assert!(!has_active_plan(&all_completed));

    let with_pending = vec![
        PlanStep {
            content: "Step 1".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        },
        PlanStep {
            content: "Step 2".to_string(),
            status: PlanStepStatus::Pending,
            priority: None,
        },
    ];
    assert!(has_active_plan(&with_pending));

    let with_in_progress = vec![PlanStep {
        content: "Step 1".to_string(),
        status: PlanStepStatus::InProgress,
        priority: None,
    }];
    assert!(has_active_plan(&with_in_progress));
}

#[test]
fn settle_turn_plan_steps_promotes_trailing_in_progress_only_on_completed_turn_without_pending() {
    use std::borrow::Cow;

    use super::{TurnOutcome, settle_turn_plan_steps};

    let trailing_in_progress = vec![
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
    ];
    let settled = settle_turn_plan_steps(&trailing_in_progress, TurnOutcome::Completed);

    assert!(matches!(settled, Cow::Owned(_)));
    assert!(
        settled
            .iter()
            .all(|step| step.status == PlanStepStatus::Completed)
    );

    // Parallel final steps with no pending work also settle cleanly.
    let parallel_final = vec![
        PlanStep {
            content: "Step 1".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        },
        PlanStep {
            content: "Step 2a".to_string(),
            status: PlanStepStatus::InProgress,
            priority: None,
        },
        PlanStep {
            content: "Step 2b".to_string(),
            status: PlanStepStatus::InProgress,
            priority: None,
        },
    ];
    let settled_parallel = settle_turn_plan_steps(&parallel_final, TurnOutcome::Completed);

    assert!(
        settled_parallel
            .iter()
            .all(|step| step.status == PlanStepStatus::Completed)
    );

    // Cancelled and errored turns keep InProgress unchanged.
    for outcome in [TurnOutcome::Cancelled, TurnOutcome::Error] {
        let unchanged = settle_turn_plan_steps(&trailing_in_progress, outcome);
        assert!(matches!(unchanged, Cow::Borrowed(_)));
        assert_eq!(unchanged[1].status, PlanStepStatus::InProgress);
    }

    // Plans with remaining Pending steps are left untouched even on Completed turns.
    let with_pending = vec![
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
    let paused = settle_turn_plan_steps(&with_pending, TurnOutcome::Completed);

    assert!(matches!(paused, Cow::Borrowed(_)));
    assert_eq!(paused[1].status, PlanStepStatus::InProgress);
    assert_eq!(paused[2].status, PlanStepStatus::Pending);

    // Already-completed plans borrow without reallocating.
    let already_done = vec![PlanStep {
        content: "Step 1".to_string(),
        status: PlanStepStatus::Completed,
        priority: None,
    }];

    assert!(matches!(
        settle_turn_plan_steps(&already_done, TurnOutcome::Completed),
        Cow::Borrowed(_)
    ));
}

#[test]
fn derive_last_chat_activity_at_ms_tracks_user_assistant_and_settled_turns() {
    use nmd_base::id::TranscriptItemId;

    use super::{
        AssistantMessageItem, TranscriptItem, TurnOutcome, TurnStatusItem, UserMessageItem,
        derive_last_chat_activity_at_ms,
    };

    assert_eq!(derive_last_chat_activity_at_ms(&[]), None);

    let items = vec![
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u-1"),
            turn: 1,
            text: "First".to_string(),
            attachments: Vec::new(),
            references: None,
            async_question_replies: None,
            created_at_ms: 10_000,
        })),
        TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from("a-1"),
            turn: 1,
            text: "Reply 1".to_string(),
            images: None,
            async_questions: None,
            streaming: false,
            created_at_ms: 12_000,
        })),
        TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
            id: TranscriptItemId::from("ts-1"),
            turn: 1,
            status: TurnOutcome::Completed,
            started_at_ms: 10_000,
            ended_at_ms: 15_000,
            duration_ms: 5_000,
            plan: None,
            created_at_ms: 15_000,
        })),
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u-2"),
            turn: 2,
            text: "Second".to_string(),
            attachments: Vec::new(),
            references: None,
            async_question_replies: None,
            created_at_ms: 45_000,
        })),
    ];
    assert_eq!(derive_last_chat_activity_at_ms(&items), Some(45_000));
}

#[test]
fn context_usage_preserves_legacy_json_and_rich_detail_round_trip() {
    use super::{ContextUsage, ContextUsageScope, ScopedTokenUsage, TokenUsageBreakdown};

    let legacy: ContextUsage =
        serde_json::from_str(r#"{"usedTokens":12000,"windowTokens":200000}"#)
            .expect("legacy context usage");
    assert_eq!(legacy, ContextUsage::new(12_000, 200_000));
    assert_eq!(legacy.used_percent(), Some(6));
    assert_eq!(legacy.max_tokens(), Some(200_000));
    let unknown_window = ContextUsage::new(12_000, 0);
    assert_eq!(unknown_window.max_tokens(), None);
    assert_eq!(unknown_window.used_ratio(), None);
    assert_eq!(unknown_window.used_percent(), None);

    let rich = ContextUsage {
        used_tokens: 150_000,
        window_tokens: 200_000,
        current: Some(TokenUsageBreakdown {
            total_tokens: 150_000,
            input_tokens: Some(140_000),
            cache_read_input_tokens: Some(100_000),
            cache_write_input_tokens: Some(10_000),
            output_tokens: Some(10_000),
            reasoning_output_tokens: Some(3_000),
        }),
        cumulative: Some(ScopedTokenUsage {
            scope: ContextUsageScope::Thread,
            breakdown: TokenUsageBreakdown::total_only(420_000),
        }),
    };
    let encoded = serde_json::to_string(&rich).expect("serialize rich context usage");
    let decoded: ContextUsage =
        serde_json::from_str(&encoded).expect("deserialize rich context usage");

    assert_eq!(decoded, rich);
    assert_eq!(decoded.used_percent(), Some(75));
}

#[test]
fn chat_phase_and_tool_call_type_as_str_match_serde_snake_case() {
    use super::{ChatPhase, ToolCallType};

    let phases = [
        ChatPhase::Idle,
        ChatPhase::Starting,
        ChatPhase::Replaying,
        ChatPhase::Ready,
        ChatPhase::Prompting,
        ChatPhase::AwaitingPermission,
        ChatPhase::Cancelling,
        ChatPhase::AuthRequired,
        ChatPhase::Error,
        ChatPhase::Closed,
    ];

    for phase in phases {
        let json = serde_json::to_value(phase).expect("serialize ChatPhase");
        assert_eq!(json, serde_json::Value::String(phase.as_str().to_string()));
    }

    assert_eq!(
        ChatPhase::AwaitingPermission.as_str(),
        "awaiting_permission"
    );
    assert_eq!(ChatPhase::AuthRequired.as_str(), "auth_required");

    let tool_types = [
        ToolCallType::Read,
        ToolCallType::Edit,
        ToolCallType::Delete,
        ToolCallType::Move,
        ToolCallType::Search,
        ToolCallType::Execute,
        ToolCallType::Think,
        ToolCallType::Fetch,
        ToolCallType::SwitchMode,
        ToolCallType::Other,
    ];

    for tool_type in tool_types {
        let json = serde_json::to_value(tool_type).expect("serialize ToolCallType");
        assert_eq!(
            json,
            serde_json::Value::String(tool_type.as_str().to_string())
        );
    }

    assert_eq!(ToolCallType::SwitchMode.as_str(), "switch_mode");
}

#[test]
fn precomputed_tool_diff_content_hash_serializes_as_js_safe_string_and_accepts_legacy_numbers() {
    use super::{PrecomputedToolDiff, ToolDiffHunk};

    let diff = PrecomputedToolDiff {
        added: 2,
        deleted: 1,
        content_hash: u64::MAX,
        hunks: vec![ToolDiffHunk {
            old_start: 1,
            old_count: 1,
            new_start: 1,
            new_count: 2,
            omitted_before: 0,
            lines: vec!["-old".to_string(), "+new".to_string(), "+extra".to_string()],
        }],
    };

    let encoded = serde_json::to_value(&diff).expect("serialize PrecomputedToolDiff");
    assert_eq!(encoded["contentHash"], "18446744073709551615");

    let decoded_str: PrecomputedToolDiff =
        serde_json::from_value(encoded).expect("deserialize string contentHash");
    assert_eq!(decoded_str, diff);

    let legacy_int = r#"{"added":2,"deleted":1,"contentHash":18446744073709551615,"hunks":[]}"#;
    let decoded_int: PrecomputedToolDiff =
        serde_json::from_str(legacy_int).expect("deserialize legacy integer contentHash");
    assert_eq!(decoded_int.content_hash, u64::MAX);

    let legacy_js_float =
        r#"{"added":2,"deleted":1,"contentHash":1.8446744073709552e19,"hunks":[]}"#;
    let decoded_float: PrecomputedToolDiff =
        serde_json::from_str(legacy_js_float).expect("deserialize legacy float contentHash");
    assert_eq!(decoded_float.content_hash, u64::MAX);
}

#[test]
fn normalized_protocol_extension_fields_are_backwards_compatible_and_omit_defaults() {
    use nmd_base::id::{ToolCallId, TranscriptItemId};

    use super::{
        AsyncQuestionAnswer, ChatConfigOption, ConfigOptionPresentation, ConfigSelectOption,
        McpToolTarget, QueuedPromptItem, ToolCallItem, ToolCallStatus, ToolCallType,
        UserMessageItem,
    };

    let legacy_tool_json = r#"{
        "id": "tc-1",
        "turn": 1,
        "toolCallId": "call-1",
        "name": "read_file",
        "title": "Read main.rs",
        "toolType": "read",
        "status": "completed",
        "createdAtMs": 1000
    }"#;
    let legacy_tool: ToolCallItem =
        serde_json::from_str(legacy_tool_json).expect("deserialize legacy tool");

    assert_eq!(legacy_tool.input_summary, None);
    assert_eq!(legacy_tool.local_image_paths, None);
    assert_eq!(legacy_tool.mcp_target, None);
    assert!(!legacy_tool.is_internal_progress);
    assert_eq!(legacy_tool.focus_label, None);

    let encoded_default = serde_json::to_value(&legacy_tool).expect("serialize default tool");
    assert!(encoded_default.get("inputSummary").is_none());
    assert!(encoded_default.get("localImagePaths").is_none());
    assert!(encoded_default.get("mcpTarget").is_none());
    assert!(encoded_default.get("isInternalProgress").is_none());
    assert!(encoded_default.get("focusLabel").is_none());

    let enriched_tool = ToolCallItem {
        id: TranscriptItemId::from("tc-2"),
        turn: 1,
        tool_call_id: ToolCallId::from("call-2"),
        name: "call_mcp_tool".to_string(),
        title: "Render HTML".to_string(),
        tool_type: ToolCallType::Other,
        status: ToolCallStatus::Completed,
        locations: Vec::new(),
        diffs: None,
        images: None,
        html_render: None,
        input_text: None,
        output_text: None,
        exit_code: Some(0),
        input_summary: Some("chart.html".to_string()),
        local_image_paths: Some(vec!["/tmp/a.png".to_string()]),
        mcp_target: McpToolTarget::new("niumadev_ui", Some("html_render".to_string())),
        is_internal_progress: true,
        focus_label: Some("Rendering diagram".to_string()),
        created_at_ms: 2000,
    };

    let roundtrip_tool: ToolCallItem = serde_json::from_value(
        serde_json::to_value(&enriched_tool).expect("serialize enriched tool"),
    )
    .expect("deserialize enriched tool");
    assert_eq!(roundtrip_tool, enriched_tool);

    let answer = AsyncQuestionAnswer {
        source_message_id: "msg-1".to_string(),
        question_index: 0,
        question: "Proceed?".to_string(),
        answer: "Yes".to_string(),
    };

    let user = UserMessageItem {
        id: TranscriptItemId::from("u-1"),
        turn: 2,
        text: "Yes".to_string(),
        attachments: Vec::new(),
        references: None,
        async_question_replies: Some(vec![answer.clone()]),
        created_at_ms: 3000,
    };

    let roundtrip_user: UserMessageItem =
        serde_json::from_value(serde_json::to_value(&user).expect("serialize user"))
            .expect("deserialize user");
    assert_eq!(roundtrip_user, user);

    let queued = QueuedPromptItem {
        id: "q-1".to_string(),
        text: "Yes".to_string(),
        async_question_message_id: Some("msg-1".to_string()),
        async_question_replies: Some(vec![answer]),
        attachments: Vec::new(),
        references: None,
        created_at_ms: 3001,
        editing: None,
    };

    let roundtrip_queued: QueuedPromptItem =
        serde_json::from_value(serde_json::to_value(&queued).expect("serialize queued"))
            .expect("deserialize queued");
    assert_eq!(roundtrip_queued, queued);

    let opt = ChatConfigOption::select(
        "service_tier",
        "Service Tier",
        "default",
        vec![ConfigSelectOption::new("default", "Default")],
    )
    .with_presentation(ConfigOptionPresentation {
        show_in_summary_pill: true,
        hide_summary_when_default: true,
    });
    let opt_json = serde_json::to_value(&opt).expect("serialize config option");

    assert_eq!(opt_json["presentation"]["showInSummaryPill"], true);
    assert_eq!(opt_json["presentation"]["hideSummaryWhenDefault"], true);

    let roundtrip_opt: ChatConfigOption =
        serde_json::from_value(opt_json).expect("deserialize config option");
    assert_eq!(roundtrip_opt, opt);
}
