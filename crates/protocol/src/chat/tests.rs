//! Unit tests for chat protocol types, outline previews, question folding, and HTML render parsing.

use super::{PlanStep, PlanStepStatus};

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
