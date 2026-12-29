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

#[test]
fn background_task_merge_with_previous_preserves_metadata_and_derives_duration() {
    use nmd_base::id::{BackgroundTaskId, ToolCallId};

    use super::{BackgroundTask, BackgroundTaskStatus, BackgroundTaskType};

    let started = BackgroundTask {
        task_id: BackgroundTaskId::from("task-1"),
        group_id: "default".to_string(),
        turn: 2,
        task_type: BackgroundTaskType::Command,
        label: "Run cargo test".to_string(),
        command: Some("cargo test".to_string()),
        cwd: Some("/repo".to_string()),
        status: BackgroundTaskStatus::Running,
        started_at_ms: 1_000,
        output_file: Some("/tmp/task-1.log".to_string()),
        parent_tool_call_id: Some(ToolCallId::from("tc-1")),
        can_stop: Some(true),
        has_output: Some(true),
        ..BackgroundTask::default()
    };

    // Follow-up settlement omits command, cwd, output_file, and uses generic placeholder label.
    let settled = BackgroundTask {
        task_id: BackgroundTaskId::from("task-1"),
        group_id: String::new(),
        turn: 0,
        task_type: BackgroundTaskType::Unknown,
        label: "Background task".to_string(),
        status: BackgroundTaskStatus::Completed,
        started_at_ms: 0,
        settled_at_ms: Some(4_500),
        exit_code: Some(0),
        output_preview: Some("ok. 12 passed".to_string()),
        ..BackgroundTask::default()
    };

    let merged = settled.merge_with_previous(started);

    assert_eq!(merged.group_id, "default");
    assert_eq!(merged.turn, 2);
    assert_eq!(merged.task_type, BackgroundTaskType::Command);
    assert_eq!(merged.label, "Run cargo test");
    assert_eq!(merged.command.as_deref(), Some("cargo test"));
    assert_eq!(merged.cwd.as_deref(), Some("/repo"));
    assert_eq!(merged.output_file.as_deref(), Some("/tmp/task-1.log"));
    assert_eq!(merged.output_preview.as_deref(), Some("ok. 12 passed"));
    assert_eq!(merged.started_at_ms, 1_000);
    assert_eq!(merged.settled_at_ms, Some(4_500));
    assert_eq!(merged.duration_ms, Some(3_500));
    assert_eq!(merged.exit_code, Some(0));
    assert_eq!(merged.can_stop, Some(false));
    assert_eq!(merged.has_output, Some(true));
    assert_eq!(
        merged.parent_tool_call_id.as_ref().map(ToolCallId::as_str),
        Some("tc-1")
    );
}
