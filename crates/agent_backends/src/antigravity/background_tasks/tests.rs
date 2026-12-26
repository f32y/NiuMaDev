//! Unit tests for Antigravity ACP background task observation and parsing.

use std::fs;

use serde_json::{Map, json};
use tempfile::tempdir;

use super::*;
use crate::acp::normalize::normalize_session_update_params;

fn run_update(
    observer: &mut AntigravityBackgroundTaskObserver,
    payload: Value,
    is_replay: bool,
) -> (Vec<ClientEvent>, Vec<ClientEvent>) {
    let normalized = normalize_session_update_params(&payload);
    let update = payload.get("update").and_then(Value::as_object).unwrap();
    observer.observe_session_update(update, &normalized, is_replay)
}

fn session_update(session_id: &str, update: Value) -> Value {
    json!({ "sessionId": session_id, "update": update })
}

fn merge_fields(mut base: Map<String, Value>, extra: Value) -> Value {
    if let Value::Object(map) = extra {
        base.extend(map);
    }
    Value::Object(base)
}

fn tc_call(session_id: &str, id: &str, extra: Value) -> Value {
    let mut base = Map::new();
    base.insert("sessionUpdate".into(), json!("tool_call"));
    base.insert("toolCallId".into(), json!(id));
    base.insert("status".into(), json!("in_progress"));
    session_update(session_id, merge_fields(base, extra))
}

fn tc_update(session_id: &str, id: &str, status: &str, extra: Value) -> Value {
    let mut base = Map::new();
    base.insert("sessionUpdate".into(), json!("tool_call_update"));
    base.insert("toolCallId".into(), json!(id));
    base.insert("status".into(), json!(status));
    session_update(session_id, merge_fields(base, extra))
}

fn text_chunk(session_id: &str, kind: &str, text: &str) -> Value {
    session_update(
        session_id,
        json!({ "sessionUpdate": kind, "content": { "type": "text", "text": text } }),
    )
}

fn start_bg_cmd(
    observer: &mut AntigravityBackgroundTaskObserver,
    session_id: &str,
    call_id: &str,
    cmd: &str,
    task_id: &str,
) -> Vec<ClientEvent> {
    run_update(
        observer,
        tc_call(
            session_id,
            call_id,
            json!({ "name": "run_command", "rawInput": { "CommandLine": cmd } }),
        ),
        false,
    );

    let (_, after) = run_update(
        observer,
        tc_update(
            session_id,
            call_id,
            "completed",
            json!({ "rawOutput": format!("Tool is running as a background task with task id: {task_id}") }),
        ),
        false,
    );

    after
}

fn expect_upsert(events: &[ClientEvent]) -> &BackgroundTask {
    assert_eq!(events.len(), 1);

    match &events[0] {
        ClientEvent::BackgroundTaskUpserted(task) => task,
        _ => panic!("expected BackgroundTaskUpserted"),
    }
}

#[test]
fn antigravity_observer_tracks_explicit_background_task_and_settlement() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    let (before, after) = run_update(
        &mut observer,
        tc_call(
            "agy-1",
            "tc-1",
            json!({
                "name": "run_command",
                "title": "Run tests",
                "kind": "execute",
                "rawInput": {
                    "CommandLine": "cargo test -p nmd_app",
                    "toolSummary": "Run unit tests"
                }
            }),
        ),
        false,
    );
    assert!(before.is_empty());
    assert!(after.is_empty());

    let (_, after) = run_update(
        &mut observer,
        tc_update(
            "agy-1",
            "tc-1",
            "completed",
            json!({
                "rawOutput": "Tool is running as a background task with task id: conv-1/task-854\nTask logs are available at: C:/tmp/brain/conv-1/.system_generated/tasks/task-854.log"
            }),
        ),
        false,
    );
    let task = expect_upsert(&after);

    assert_eq!(task.task_id.as_str(), "conv-1/task-854");
    assert_eq!(task.status, BackgroundTaskStatus::Running);
    assert_eq!(task.is_daemon, Some(false));
    assert!(task.is_active_awaited());
    assert_eq!(task.output_file.as_deref(), Some("task-854.log"));

    let (_, settled) = run_update(
        &mut observer,
        text_chunk(
            "agy-1",
            "user_message_chunk",
            "<SYSTEM_MESSAGE>\nTask id \"conv-1/task-854\" finished with result:\nDuration: 17s\nCommand exited with code 0.\n</SYSTEM_MESSAGE>",
        ),
        false,
    );
    let task = expect_upsert(&settled);

    assert_eq!(task.task_id.as_str(), "conv-1/task-854");
    assert_eq!(task.status, BackgroundTaskStatus::Completed);
    assert_eq!(task.exit_code, Some(0));
    assert!(!task.is_active_awaited());
}

#[test]
fn antigravity_observer_marks_daemons_and_skips_sync_exits() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    run_update(
        &mut observer,
        tc_call(
            "agy-1",
            "tc-daemon",
            json!({
                "name": "run_command",
                "rawInput": { "CommandLine": "pnpm dev", "IsDaemon": true, "toolSummary": "Dev server" }
            }),
        ),
        false,
    );

    let (_, after) = run_update(
        &mut observer,
        tc_update(
            "agy-1",
            "tc-daemon",
            "completed",
            json!({ "rawOutput": "Tool is running as a background task with task id: conv-1/task-dev" }),
        ),
        false,
    );
    let task = expect_upsert(&after);

    assert_eq!(task.status, BackgroundTaskStatus::Running);
    assert_eq!(task.is_daemon, Some(true));
    assert!(!task.is_active_awaited());

    // Synchronous exit mentioning background text must not be promoted.
    run_update(
        &mut observer,
        tc_call(
            "agy-1",
            "tc-sync",
            json!({ "name": "run_command", "rawInput": { "CommandLine": "cargo test" } }),
        ),
        false,
    );

    let (_, sync_after) = run_update(
        &mut observer,
        tc_update(
            "agy-1",
            "tc-sync",
            "completed",
            json!({ "rawOutput": "Command exited with code 0.\nTest checked running as a background task." }),
        ),
        false,
    );
    assert!(sync_after.is_empty());
}

#[test]
fn antigravity_observer_promotes_in_turn_handoff_before_assistant_chunk() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    run_update(
        &mut observer,
        tc_call(
            "agy-1",
            "tc-handoff",
            json!({
                "name": "run_command",
                "title": "Run full suite",
                "kind": "execute",
                "rawInput": { "CommandLine": "cargo test --workspace" }
            }),
        ),
        false,
    );

    let (before, after) = run_update(
        &mut observer,
        text_chunk(
            "agy-1",
            "agent_message_chunk",
            "Waiting for tests to finish...",
        ),
        false,
    );
    assert!(after.is_empty());

    let task = expect_upsert(&before);
    assert_eq!(task.task_id.as_str(), "tc-handoff");
    assert_eq!(task.status, BackgroundTaskStatus::Running);
    assert!(task.is_active_awaited());

    // Later tool completion settles the promoted task.
    let (_, settled) = run_update(
        &mut observer,
        tc_update(
            "agy-1",
            "tc-handoff",
            "completed",
            json!({ "rawOutput": "Command exited with code 0." }),
        ),
        false,
    );
    let task = expect_upsert(&settled);

    assert_eq!(task.task_id.as_str(), "tc-handoff");
    assert_eq!(task.status, BackgroundTaskStatus::Completed);
    assert!(!task.is_active_awaited());
}

#[test]
fn antigravity_observer_only_settles_known_tasks_on_manage_task_kill() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    // Killing a task ID that was never promoted into `known_tasks` must not
    // fabricate a synthetic transcript card using the raw internal task ID.
    let (_, unknown_kill) = run_update(
        &mut observer,
        tc_update(
            "agy-1",
            "tc-kill-unknown",
            "completed",
            json!({
                "name": "manage_task",
                "rawInput": {
                    "Action": "kill",
                    "TaskId": "4f49a5b0-b8a8-448d-be58-9f3ff146c3b8/task-2"
                }
            }),
        ),
        false,
    );
    assert!(unknown_kill.is_empty());

    // Killing a tracked background task updates its status while preserving its label.
    run_update(
        &mut observer,
        tc_call(
            "agy-1",
            "tc-bg",
            json!({
                "name": "run_command",
                "rawInput": { "CommandLine": "pnpm dev", "toolSummary": "Run dev server" }
            }),
        ),
        false,
    );

    let (_, promoted) = run_update(
        &mut observer,
        tc_update(
            "agy-1",
            "tc-bg",
            "completed",
            json!({ "rawOutput": "Tool is running as a background task with task id: conv-1/task-9" }),
        ),
        false,
    );
    assert_eq!(promoted.len(), 1);

    let (_, known_kill) = run_update(
        &mut observer,
        tc_update(
            "agy-1",
            "tc-kill-known",
            "completed",
            json!({
                "name": "manage_task",
                "rawInput": { "Action": "kill", "TaskId": "conv-1/task-9" }
            }),
        ),
        false,
    );
    let task = expect_upsert(&known_kill);

    assert_eq!(task.task_id.as_str(), "conv-1/task-9");
    assert_eq!(task.label, "Run dev server");
    assert_eq!(task.status, BackgroundTaskStatus::Stopped);
    assert!(!task.is_active_awaited());
}

#[test]
fn antigravity_observer_ignores_non_background_tools_with_code_and_bg_phrases() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    // 1. Reading a source file that mentions `taskId:e`, "running in the background",
    // and even a literal Antigravity announcement must never fabricate a running task.
    run_update(
        &mut observer,
        tc_call(
            "agy-1",
            "tc-read-mainjs",
            json!({ "title": "Read main.js", "kind": "read", "rawInput": { "Path": "C:/projects/main.js" } }),
        ),
        false,
    );

    let (_, read_after) = run_update(
        &mut observer,
        tc_update(
            "agy-1",
            "tc-read-mainjs",
            "completed",
            json!({
                "rawOutput": "const x={taskId:e,label:\"running in the background\"};\nTool is running as a background task with task id: conv-1/task-854\nTask logs are available at: C:/tmp/brain/conv-1/.system_generated/tasks/task-854.log"
            }),
        ),
        false,
    );

    assert!(
        read_after.is_empty(),
        "read_file output must never be promoted into a background task"
    );
    assert!(!observer.has_active_awaited_tasks());

    // 2. Search/grep tools mentioning camelCase `taskId:t` or background text must be ignored.
    let (_, search_after) = run_update(
        &mut observer,
        tc_call(
            "agy-1",
            "tc-grep-1",
            json!({
                "name": "grep_search",
                "kind": "search",
                "status": "completed",
                "rawOutput": "main.js:20935: backgroundTaskView({taskId:t, msg:\"running in background\"})"
            }),
        ),
        false,
    );
    assert!(search_after.is_empty());
    assert!(!observer.has_active_awaited_tasks());

    // 3. Execute tool whose output contains camelCase `taskId:e` without a real announcement.
    run_update(
        &mut observer,
        tc_call(
            "agy-1",
            "tc-exec-code",
            json!({
                "name": "run_command",
                "kind": "execute",
                "rawInput": { "CommandLine": "node -e console.log('taskId:e')" }
            }),
        ),
        false,
    );

    let (_, exec_after) = run_update(
        &mut observer,
        tc_update(
            "agy-1",
            "tc-exec-code",
            "completed",
            json!({ "rawOutput": "Command output:\nconst row = { taskId:e };" }),
        ),
        false,
    );
    assert!(exec_after.is_empty());
    assert!(!observer.has_active_awaited_tasks());
}

#[test]
fn antigravity_observer_rebinds_in_turn_handoff_to_canonical_task_id() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    run_update(
        &mut observer,
        tc_call(
            "agy-1",
            "tc-handoff-rebind",
            json!({
                "name": "run_command",
                "kind": "execute",
                "rawInput": { "CommandLine": "cargo test --workspace" }
            }),
        ),
        false,
    );

    let (before, _) = run_update(
        &mut observer,
        text_chunk("agy-1", "agent_message_chunk", "Running tests..."),
        false,
    );
    assert_eq!(before.len(), 1);
    assert!(observer.has_active_awaited_tasks());

    let (_, rebound_events) = run_update(
        &mut observer,
        tc_update(
            "agy-1",
            "tc-handoff-rebind",
            "completed",
            json!({ "rawOutput": "Tool is running as a background task with task id: conv-1/task-77" }),
        ),
        false,
    );

    assert_eq!(rebound_events.len(), 2);
    assert!(matches!(
        &rebound_events[0],
        ClientEvent::BackgroundTaskRebound { from_task_id, to_task_id }
            if from_task_id.as_str() == "tc-handoff-rebind"
                && to_task_id.as_str() == "conv-1/task-77"
    ));
    assert!(matches!(
        &rebound_events[1],
        ClientEvent::BackgroundTaskUpserted(task)
            if task.task_id.as_str() == "conv-1/task-77"
                && task.status == BackgroundTaskStatus::Running
    ));

    let (_, settled) = run_update(
        &mut observer,
        text_chunk(
            "agy-1",
            "user_message_chunk",
            "<SYSTEM_MESSAGE>\nTask id \"conv-1/task-77\" finished with result:\nCommand exited with code 0.\n</SYSTEM_MESSAGE>",
        ),
        false,
    );
    assert_eq!(settled.len(), 1);
    assert!(
        !observer.has_active_awaited_tasks(),
        "old provisional tool_call_id must not remain orphaned as an active background task"
    );
}

#[test]
fn antigravity_observer_tracks_split_manage_task_kill_and_list() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    for (call_id, task_id) in [("tc-a", "conv-1/task-10"), ("tc-b", "conv-1/task-11")] {
        start_bg_cmd(&mut observer, "agy-1", call_id, "cargo test", task_id);
    }

    assert!(observer.has_active_awaited_tasks());

    // Split ACP manage_task(kill): rawInput only on `tool_call`, completion on `tool_call_update`
    // without repeating `name` or `rawInput`.
    run_update(
        &mut observer,
        tc_call(
            "agy-1",
            "tc-kill-split",
            json!({
                "name": "manage_task",
                "rawInput": { "Action": "kill", "TaskId": "conv-1/task-10" }
            }),
        ),
        false,
    );

    let (_, kill_after) = run_update(
        &mut observer,
        tc_update(
            "agy-1",
            "tc-kill-split",
            "completed",
            json!({ "rawOutput": "Task \"conv-1/task-10\" cancelled." }),
        ),
        false,
    );
    let killed = expect_upsert(&kill_after);

    assert_eq!(killed.task_id.as_str(), "conv-1/task-10");
    assert_eq!(killed.status, BackgroundTaskStatus::Stopped);
    assert!(observer.has_active_awaited_tasks());

    // An empty manage_task(list) response settles the remaining active background job.
    run_update(
        &mut observer,
        tc_call(
            "agy-1",
            "tc-list-split",
            json!({ "name": "manage_task", "rawInput": { "Action": "list" } }),
        ),
        false,
    );

    let (_, list_after) = run_update(
        &mut observer,
        tc_update(
            "agy-1",
            "tc-list-split",
            "completed",
            json!({ "rawOutput": "You have 0 background task(s) currently running:\n[]" }),
        ),
        false,
    );
    let done = expect_upsert(&list_after);

    assert_eq!(done.task_id.as_str(), "conv-1/task-11");
    assert_eq!(done.status, BackgroundTaskStatus::Completed);
    assert!(!observer.has_active_awaited_tasks());
}

#[test]
fn antigravity_transcript_reconciliation_settles_tasks_idempotently() {
    let dir = tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();

    let logs_dir = root
        .join("brain")
        .join("parent-conv-99")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&logs_dir).expect("create logs dir");

    let jsonl = [
        json!({
            "step_index": 11,
            "source": "MODEL",
            "type": "GENERIC",
            "status": "DONE",
            "content": "Created At: 2026-12-09T10:07:40+08:00\nCompleted At: 2026-12-09T10:07:41+08:00\nTask \"parent-conv-99/task-3\" cancelled."
        })
        .to_string(),
        json!({
            "step_index": 14,
            "source": "SYSTEM",
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "content": "<SYSTEM_MESSAGE>\n[Message] sender=parent-conv-99/task-2 content=Task id \"parent-conv-99/task-2\" finished with result:\nCommand exited with code 0.\n</SYSTEM_MESSAGE>"
        })
        .to_string(),
    ]
    .join("\n");
    fs::write(logs_dir.join("transcript.jsonl"), jsonl).expect("write transcript");

    let mut observer = AntigravityBackgroundTaskObserver::default();

    for (call_id, task_id) in [
        ("tc-2", "parent-conv-99/task-2"),
        ("tc-3", "parent-conv-99/task-3"),
    ] {
        start_bg_cmd(&mut observer, "parent-conv-99", call_id, "rg foo", task_id);
    }

    assert!(observer.has_active_awaited_tasks());
    let texts = read_antigravity_session_notification_texts(&[root], "parent-conv-99");
    assert_eq!(texts.len(), 2);

    let settled: Vec<_> = texts
        .iter()
        .flat_map(|text| observer.observe_notification_text(text))
        .collect();
    assert_eq!(settled.len(), 2);
    assert!(!observer.has_active_awaited_tasks());

    // Re-feeding the same transcript tail must be idempotent and emit no duplicate updates.
    let second_pass: Vec<_> = texts
        .iter()
        .flat_map(|text| observer.observe_notification_text(text))
        .collect();
    assert!(second_pass.is_empty());
}

#[test]
fn antigravity_observer_ignores_mcp_execute_tools_and_quoted_code_output() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    // 1. MCP tools reported with `kind: "execute"` must never trigger handoff or promotion.
    run_update(
        &mut observer,
        tc_call(
            "agy-1",
            "tc-mcp-slice",
            json!({
                "name": "call_mcp_tool",
                "title": "MCP Tool run_batch",
                "kind": "execute",
                "rawInput": {
                    "ServerName": "fastsh",
                    "ToolName": "run_batch",
                    "Arguments": { "cmds": ["slice background_tasks.rs:1635-1655"] }
                }
            }),
        ),
        false,
    );

    let (before_chunk, _) = run_update(
        &mut observer,
        text_chunk("agy-1", "agent_message_chunk", "Checking files..."),
        false,
    );

    assert!(
        before_chunk.is_empty(),
        "in-flight MCP tool must not trigger in-turn background handoff"
    );

    let (_, mcp_after) = run_update(
        &mut observer,
        tc_update(
            "agy-1",
            "tc-mcp-slice",
            "completed",
            json!({
                "rawOutput": "==> background_tasks.rs:1635-1655 <==\n1642: \"rawOutput\": \"Tool is running as a background task with task id: conv-1/task-854\\nTask logs are available at: C:/tmp/conv-1/.system_generated/tasks/task-854.log\""
            }),
        ),
        false,
    );

    assert!(
        mcp_after.is_empty(),
        "MCP tool output slicing test fixtures must never promote a background task"
    );
    assert!(!observer.has_active_awaited_tasks());

    // 2. Unnamed MCP tool_call with only `ServerName`/`ToolName` + `kind: "execute"`.
    run_update(
        &mut observer,
        tc_call(
            "agy-1",
            "tc-mcp-unnamed",
            json!({
                "title": "MCP Tool run",
                "kind": "execute",
                "rawInput": {
                    "ServerName": "fastsh",
                    "ToolName": "run",
                    "Arguments": { "cmd": "rg task" }
                }
            }),
        ),
        false,
    );

    let (_, unnamed_mcp_after) = run_update(
        &mut observer,
        tc_update(
            "agy-1",
            "tc-mcp-unnamed",
            "completed",
            json!({ "rawOutput": "Tool is running as a background task with task id: conv-1/task-999" }),
        ),
        false,
    );
    assert!(unnamed_mcp_after.is_empty());
    assert!(!observer.has_active_awaited_tasks());

    // 3. Real `run_command` printing diffs or quoted source lines without a sync exit footer.
    run_update(
        &mut observer,
        tc_call(
            "agy-1",
            "tc-cmd-diff",
            json!({ "name": "run_command", "kind": "execute", "rawInput": { "CommandLine": "git diff" } }),
        ),
        false,
    );

    let (_, diff_after) = run_update(
        &mut observer,
        tc_update(
            "agy-1",
            "tc-cmd-diff",
            "completed",
            json!({
                "rawOutput": "+    let line = \"Tool is running as a background task with task id: conv-1/task-700\";\n1642: \"rawOutput\": \"Tool is running as a background task with task id: conv-1/task-854\""
            }),
        ),
        false,
    );
    assert!(diff_after.is_empty());
    assert!(!observer.has_active_awaited_tasks());
}

#[test]
fn antigravity_observer_recognizes_unnamed_manage_task_list_settlement() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    start_bg_cmd(
        &mut observer,
        "agy-1",
        "tc-real-bg",
        "cargo test",
        "conv-1/task-42",
    );

    assert!(observer.has_active_awaited_tasks());

    // Split manage_task(list) without `name` and without `TaskId` must still settle tasks.
    run_update(
        &mut observer,
        tc_call(
            "agy-1",
            "tc-list-unnamed",
            json!({ "title": "List background tasks", "rawInput": { "Action": "list" } }),
        ),
        false,
    );

    let (_, settled) = run_update(
        &mut observer,
        tc_update(
            "agy-1",
            "tc-list-unnamed",
            "completed",
            json!({ "rawOutput": "No background tasks are currently running." }),
        ),
        false,
    );
    let task = expect_upsert(&settled);

    assert_eq!(task.task_id.as_str(), "conv-1/task-42");
    assert_eq!(task.status, BackgroundTaskStatus::Completed);
    assert!(!observer.has_active_awaited_tasks());
}

#[test]
fn antigravity_observer_schedule_timer_in_turn_handoff_and_completion() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    let (before, after) = run_update(
        &mut observer,
        tc_call(
            "agy-1",
            "call_timer_1",
            json!({
                "name": "schedule",
                "title": "Run schedule",
                "kind": "other",
                "rawInput": {
                    "DurationSeconds": 150,
                    "Prompt": "Check fastsh session s1 for release build completion."
                }
            }),
        ),
        false,
    );
    assert!(before.is_empty());
    assert!(after.is_empty());

    // Assistant replies while timer is waiting -> promoted as an active Monitor task with summary.
    let (before_chunk, after_chunk) = run_update(
        &mut observer,
        text_chunk(
            "agy-1",
            "agent_message_chunk",
            "Waiting for release build...",
        ),
        false,
    );
    assert!(after_chunk.is_empty());

    let expected_summary =
        Some("Timer: 2m 30s\nPrompt: Check fastsh session s1 for release build completion.");
    let task = expect_upsert(&before_chunk);
    assert_eq!(task.task_id.as_str(), "call_timer_1");
    assert_eq!(task.task_type, BackgroundTaskType::Monitor);
    assert_eq!(task.status, BackgroundTaskStatus::Running);
    assert_eq!(task.has_output, Some(true));
    assert_eq!(task.summary.as_deref(), expected_summary);

    assert!(observer.has_active_tasks());
    assert!(observer.has_active_awaited_tasks());

    // Timer expires: completed update with no rawOutput must settle instead of spawning a zombie.
    let (_, settled) = run_update(
        &mut observer,
        tc_update("agy-1", "call_timer_1", "completed", json!({})),
        false,
    );
    let task = expect_upsert(&settled);
    assert_eq!(task.task_id.as_str(), "call_timer_1");
    assert_eq!(task.status, BackgroundTaskStatus::Completed);
    assert_eq!(task.has_output, Some(true));
    assert_eq!(task.summary.as_deref(), expected_summary);

    assert!(!observer.has_active_tasks());
    assert!(!observer.has_active_awaited_tasks());
}

#[test]
fn antigravity_observer_schedule_completion_without_handoff_does_not_create_zombie_task() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    run_update(
        &mut observer,
        tc_call(
            "agy-1",
            "call_timer_direct",
            json!({
                "name": "schedule",
                "title": "Run schedule",
                "kind": "other",
                "rawInput": { "DurationSeconds": 120, "Prompt": "Check release build" }
            }),
        ),
        false,
    );

    let (_, after) = run_update(
        &mut observer,
        tc_update("agy-1", "call_timer_direct", "completed", json!({})),
        false,
    );

    assert!(
        after.is_empty(),
        "completed schedule without background announcement must not spawn a zombie Running task"
    );
    assert!(!observer.has_active_tasks());
    assert!(!observer.has_active_awaited_tasks());
}

#[test]
fn antigravity_observer_settles_explicit_one_shot_timer_on_sender_message() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    run_update(
        &mut observer,
        tc_call(
            "agy-1",
            "call_sched_explicit",
            json!({
                "name": "schedule",
                "rawInput": {
                    "DurationSeconds": 150,
                    "Prompt": "Check fastsh session s1 for release build completion."
                }
            }),
        ),
        false,
    );

    let (_, promoted) = run_update(
        &mut observer,
        tc_update(
            "agy-1",
            "call_sched_explicit",
            "completed",
            json!({
                "rawOutput": "Tool is running as a background task with task id: conv-1/task-191\nTask Description: Timer: 2m 30s, Prompt: Check fastsh session s1 for release build completion.\nTask logs are available at: file:///C:/tmp/brain/conv-1/.system_generated/tasks/task-191.log"
            }),
        ),
        false,
    );
    assert_eq!(promoted.len(), 1);
    assert!(observer.has_active_tasks());

    let settled = observer.observe_notification_text(
        "<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-14T08:25:37Z sender=conv-1/task-191 priority=MESSAGE_PRIORITY_HIGH content=Check fastsh session s1 for release build completion.\n</SYSTEM_MESSAGE>",
    );
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].task_id.as_str(), "conv-1/task-191");
    assert_eq!(settled[0].status, BackgroundTaskStatus::Completed);
    assert_eq!(
        settled[0].output_preview.as_deref(),
        Some("Check fastsh session s1 for release build completion.")
    );
    assert_eq!(settled[0].has_output, Some(true));
    assert!(!observer.has_active_tasks());
}

#[test]
fn antigravity_observer_ignores_still_running_and_recurring_cron_sender_messages() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    // 1. Background run_command must NOT settle on NotificationTimeoutSeconds heartbeat.
    start_bg_cmd(
        &mut observer,
        "agy-1",
        "tc-cmd-hb",
        "cargo build --release",
        "conv-1/task-50",
    );

    let heartbeat = observer.observe_notification_text(
        "<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-14T08:25:37Z sender=conv-1/task-50 priority=MESSAGE_PRIORITY_HIGH content=Background command is still running after 180s: cargo build --release\n</SYSTEM_MESSAGE>",
    );
    assert!(heartbeat.is_empty());
    assert!(observer.has_active_awaited_tasks());

    // 2. Recurring cron schedule must NOT settle on a single periodic firing.
    run_update(
        &mut observer,
        tc_call(
            "agy-1",
            "tc-cron",
            json!({
                "name": "schedule",
                "rawInput": { "CronExpression": "*/5 * * * *", "Prompt": "Check deployment health" }
            }),
        ),
        false,
    );

    run_update(
        &mut observer,
        tc_update(
            "agy-1",
            "tc-cron",
            "completed",
            json!({ "rawOutput": "Tool is running as a background task with task id: conv-1/task-51" }),
        ),
        false,
    );

    let cron_tick = observer.observe_notification_text(
        "<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-14T08:30:00Z sender=conv-1/task-51 priority=MESSAGE_PRIORITY_HIGH content=Check deployment health\n</SYSTEM_MESSAGE>",
    );
    assert!(cron_tick.is_empty());
    assert!(observer.has_active_tasks());
}

#[test]
fn antigravity_observer_preserves_output_and_log_file_on_settlement() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    // 1. In-turn handoff command settling via tool_call_update preserves output_preview.
    run_update(
        &mut observer,
        tc_call(
            "agy-1",
            "tc-handoff-out",
            json!({ "name": "run_command", "kind": "execute", "rawInput": { "CommandLine": "cargo test" } }),
        ),
        false,
    );

    run_update(
        &mut observer,
        text_chunk("agy-1", "agent_message_chunk", "Running tests..."),
        false,
    );

    let (_, settled_handoff) = run_update(
        &mut observer,
        tc_update(
            "agy-1",
            "tc-handoff-out",
            "completed",
            json!({ "rawOutput": "Command exited with code 0.\nAll 42 tests passed." }),
        ),
        false,
    );
    let task = expect_upsert(&settled_handoff);

    assert_eq!(task.status, BackgroundTaskStatus::Completed);
    assert_eq!(task.has_output, Some(true));
    assert!(
        task.output_preview
            .as_deref()
            .is_some_and(|text| text.contains("All 42 tests passed."))
    );

    // 2. Background task settling via SYSTEM_MESSAGE attaches output_preview and log_file.
    start_bg_cmd(
        &mut observer,
        "agy-1",
        "tc-bg-msg",
        "cargo build",
        "conv-1/task-88",
    );

    let settled_msg = observer.observe_notification_text(
        "<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-14T08:30:00Z sender=conv-1/task-88 content=Task id \"conv-1/task-88\" finished with result:\nDuration: 12s\nCommand exited with code 0.\n\nCommand output:\nBuild succeeded\nLog: file:///C:/tmp/brain/conv-1/.system_generated/tasks/task-88.log\n</SYSTEM_MESSAGE>",
    );

    assert_eq!(settled_msg.len(), 1);
    assert_eq!(settled_msg[0].status, BackgroundTaskStatus::Completed);
    assert_eq!(settled_msg[0].exit_code, Some(0));
    assert_eq!(settled_msg[0].output_file.as_deref(), Some("task-88.log"));
    assert_eq!(settled_msg[0].has_output, Some(true));
    assert!(
        settled_msg[0]
            .output_preview
            .as_deref()
            .is_some_and(|text| text.contains("Build succeeded"))
    );
}

#[test]
fn antigravity_observer_settles_in_turn_handoff_daemon_on_terminal_update() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    run_update(
        &mut observer,
        tc_call(
            "agy-1",
            "tc-daemon-handoff",
            json!({
                "name": "run_command",
                "kind": "execute",
                "rawInput": { "CommandLine": "pnpm dev", "IsDaemon": true }
            }),
        ),
        false,
    );

    let (before, _) = run_update(
        &mut observer,
        text_chunk("agy-1", "agent_message_chunk", "Dev server started."),
        false,
    );
    assert_eq!(before.len(), 1);
    assert!(observer.has_active_tasks());

    let (_, settled) = run_update(
        &mut observer,
        tc_update("agy-1", "tc-daemon-handoff", "completed", json!({})),
        false,
    );
    let task = expect_upsert(&settled);
    assert_eq!(task.task_id.as_str(), "tc-daemon-handoff");
    assert_eq!(task.status, BackgroundTaskStatus::Completed);
    assert!(!observer.has_active_tasks());
}
