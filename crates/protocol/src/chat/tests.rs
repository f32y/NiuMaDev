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
