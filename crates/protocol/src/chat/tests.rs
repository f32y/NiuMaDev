//! Unit tests for chat protocol types, outline previews, question folding, and HTML render parsing.

use super::{PlanStep, PlanStepStatus, SlashCommand, SlashCommandKind, has_active_plan};

#[test]
fn slash_command_serde_roundtrip_and_legacy_defaults() {
    let legacy: SlashCommand =
        serde_json::from_str(r#"{"name":"compact","description":"Summarize conversation"}"#)
            .expect("deserialize legacy slash command");

    assert_eq!(legacy.name, "compact");
    assert_eq!(legacy.description, "Summarize conversation");
    assert_eq!(legacy.kind, SlashCommandKind::Command);
    assert_eq!(legacy.argument_hint, None);
    assert_eq!(legacy.path, None);

    let skill = SlashCommand::skill(
        "review-pr",
        "Review pull request",
        Some("/skills/review-pr/SKILL.md".to_string()),
    )
    .with_argument_hint(Some("<pr-number>".to_string()));

    let encoded = serde_json::to_value(&skill).expect("serialize skill");

    assert_eq!(encoded["kind"], "skill");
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
    use super::{
        AssistantMessageItem, TranscriptItem, TurnOutcome, TurnStatusItem, UserMessageItem,
        derive_last_chat_activity_at_ms,
    };
    use crate::id::TranscriptItemId;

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
fn fold_optional_freeform_fields_collapses_companion_inputs_and_preserves_standalone() {
    use super::{QuestionField, QuestionFieldKind, QuestionOption, fold_optional_freeform_fields};

    let q1_prompt = "Which region should be scaled?";
    let q2_prompt = "How should secondary labels scale?";

    let raw = vec![
        QuestionField {
            id: "q1".to_string(),
            header: Some(q1_prompt.to_string()),
            prompt: q1_prompt.to_string(),
            input_kind: QuestionFieldKind::SingleSelect,
            options: vec![QuestionOption {
                id: "opt1".to_string(),
                label: "Option 1".to_string(),
                description: None,
                recommended: Some(true),
            }],
            required: false,
            allow_other: false,
            other_field_id: None,
            other_placeholder: None,
            default_value: None,
            min_length: None,
            min_items: None,
            max_items: None,
        },
        QuestionField {
            id: "q1_freeform".to_string(),
            header: None,
            prompt: format!("Optional free-form answer to: {q1_prompt}"),
            input_kind: QuestionFieldKind::Text,
            options: Vec::new(),
            required: false,
            allow_other: false,
            other_field_id: None,
            other_placeholder: None,
            default_value: None,
            min_length: None,
            min_items: None,
            max_items: None,
        },
        QuestionField {
            id: "q2".to_string(),
            header: Some(q2_prompt.to_string()),
            prompt: q2_prompt.to_string(),
            input_kind: QuestionFieldKind::MultiSelect,
            options: vec![QuestionOption {
                id: "opt2".to_string(),
                label: "Option 2".to_string(),
                description: None,
                recommended: None,
            }],
            required: false,
            allow_other: false,
            other_field_id: None,
            other_placeholder: None,
            default_value: None,
            min_length: None,
            min_items: None,
            max_items: None,
        },
        QuestionField {
            id: "q2_freeform".to_string(),
            header: None,
            prompt: format!("Optional free-form answer to: {q2_prompt}"),
            input_kind: QuestionFieldKind::Text,
            options: Vec::new(),
            required: false,
            allow_other: false,
            other_field_id: None,
            other_placeholder: None,
            default_value: None,
            min_length: None,
            min_items: None,
            max_items: None,
        },
        QuestionField {
            id: "notes".to_string(),
            header: Some("Notes".to_string()),
            prompt: "Additional optional notes".to_string(),
            input_kind: QuestionFieldKind::Text,
            options: Vec::new(),
            required: false,
            allow_other: false,
            other_field_id: None,
            other_placeholder: None,
            default_value: None,
            min_length: None,
            min_items: None,
            max_items: None,
        },
    ];

    let folded = fold_optional_freeform_fields(raw);

    assert_eq!(folded.len(), 3);
    assert_eq!(folded[0].id, "q1");
    assert!(folded[0].allow_other);
    assert_eq!(folded[0].other_field_id.as_deref(), Some("q1_freeform"));
    assert_eq!(folded[1].id, "q2");
    assert!(folded[1].allow_other);
    assert_eq!(folded[1].other_field_id.as_deref(), Some("q2_freeform"));
    assert_eq!(folded[2].id, "notes");
    assert_eq!(folded[2].other_field_id, None);
}
