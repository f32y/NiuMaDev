//! Unit tests for Antigravity ACP background task observation and parsing.

use std::fs;

use serde_json::json;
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

#[test]
fn antigravity_observer_tracks_explicit_background_task_and_settlement() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    let (before, after) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-1",
                "name": "run_command",
                "title": "Run tests",
                "kind": "execute",
                "status": "in_progress",
                "rawInput": {
                    "CommandLine": "cargo test -p nmd_app",
                    "toolSummary": "Run unit tests"
                }
            }
        }),
        false,
    );

    assert!(before.is_empty());
    assert!(after.is_empty());

    let (_, after) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-1",
                "status": "completed",
                "rawOutput": "Tool is running as a background task with task id: conv-1/task-854\nTask logs are available at: C:/tmp/brain/conv-1/.system_generated/tasks/task-854.log"
            }
        }),
        false,
    );

    assert_eq!(after.len(), 1);

    match &after[0] {
        ClientEvent::BackgroundTaskUpserted(task) => {
            assert_eq!(task.task_id.as_str(), "conv-1/task-854");
            assert_eq!(task.status, BackgroundTaskStatus::Running);
            assert_eq!(task.is_daemon, Some(false));
            assert!(task.is_active_awaited());
            assert_eq!(task.output_file.as_deref(), Some("task-854.log"));
        }
        _ => panic!("expected BackgroundTaskUpserted"),
    }

    let (_, settled) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "user_message_chunk",
                "content": {
                    "type": "text",
                    "text": "<SYSTEM_MESSAGE>\nTask id \"conv-1/task-854\" finished with result:\nDuration: 17s\nCommand exited with code 0.\n</SYSTEM_MESSAGE>"
                }
            }
        }),
        false,
    );

    assert_eq!(settled.len(), 1);

    match &settled[0] {
        ClientEvent::BackgroundTaskUpserted(task) => {
            assert_eq!(task.task_id.as_str(), "conv-1/task-854");
            assert_eq!(task.status, BackgroundTaskStatus::Completed);
            assert_eq!(task.exit_code, Some(0));
            assert!(!task.is_active_awaited());
        }
        _ => panic!("expected settled BackgroundTaskUpserted"),
    }
}

#[test]
fn antigravity_observer_marks_daemons_and_skips_sync_exits() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-daemon",
                "name": "run_command",
                "status": "in_progress",
                "rawInput": {
                    "CommandLine": "pnpm dev",
                    "IsDaemon": true,
                    "toolSummary": "Dev server"
                }
            }
        }),
        false,
    );

    let (_, after) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-daemon",
                "status": "completed",
                "rawOutput": "Tool is running as a background task with task id: conv-1/task-dev"
            }
        }),
        false,
    );

    assert_eq!(after.len(), 1);

    match &after[0] {
        ClientEvent::BackgroundTaskUpserted(task) => {
            assert_eq!(task.status, BackgroundTaskStatus::Running);
            assert_eq!(task.is_daemon, Some(true));
            assert!(!task.is_active_awaited());
        }
        _ => panic!("expected daemon BackgroundTaskUpserted"),
    }

    // Synchronous exit mentioning background text must not be promoted.
    run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-sync",
                "name": "run_command",
                "status": "in_progress",
                "rawInput": { "CommandLine": "cargo test" }
            }
        }),
        false,
    );

    let (_, sync_after) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-sync",
                "status": "completed",
                "rawOutput": "Command exited with code 0.\nTest checked running as a background task."
            }
        }),
        false,
    );

    assert!(sync_after.is_empty());
}

#[test]
fn antigravity_observer_promotes_in_turn_handoff_before_assistant_chunk() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-handoff",
                "name": "run_command",
                "title": "Run full suite",
                "kind": "execute",
                "status": "in_progress",
                "rawInput": { "CommandLine": "cargo test --workspace" }
            }
        }),
        false,
    );

    let (before, after) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Waiting for tests to finish..." }
            }
        }),
        false,
    );

    assert_eq!(before.len(), 1);
    assert!(after.is_empty());

    match &before[0] {
        ClientEvent::BackgroundTaskUpserted(task) => {
            assert_eq!(task.task_id.as_str(), "tc-handoff");
            assert_eq!(task.status, BackgroundTaskStatus::Running);
            assert!(task.is_active_awaited());
        }
        _ => panic!("expected promoted BackgroundTaskUpserted"),
    }

    // Later tool completion settles the promoted task.
    let (_, settled) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-handoff",
                "status": "completed",
                "rawOutput": "Command exited with code 0."
            }
        }),
        false,
    );

    assert_eq!(settled.len(), 1);

    match &settled[0] {
        ClientEvent::BackgroundTaskUpserted(task) => {
            assert_eq!(task.task_id.as_str(), "tc-handoff");
            assert_eq!(task.status, BackgroundTaskStatus::Completed);
            assert!(!task.is_active_awaited());
        }
        _ => panic!("expected settled BackgroundTaskUpserted"),
    }
}

#[test]
fn antigravity_observer_only_settles_known_tasks_on_manage_task_kill() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    // Killing a task ID that was never promoted into `known_tasks` must not
    // fabricate a synthetic transcript card using the raw internal task ID.
    let (_, unknown_kill) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-kill-unknown",
                "name": "manage_task",
                "status": "completed",
                "rawInput": {
                    "Action": "kill",
                    "TaskId": "4f49a5b0-b8a8-448d-be58-9f3ff146c3b8/task-2"
                }
            }
        }),
        false,
    );

    assert!(unknown_kill.is_empty());

    // Killing a tracked background task updates its status while preserving its label.
    run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-bg",
                "name": "run_command",
                "status": "in_progress",
                "rawInput": {
                    "CommandLine": "pnpm dev",
                    "toolSummary": "Run dev server"
                }
            }
        }),
        false,
    );

    let (_, promoted) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-bg",
                "status": "completed",
                "rawOutput": "Tool is running as a background task with task id: conv-1/task-9"
            }
        }),
        false,
    );

    assert_eq!(promoted.len(), 1);

    let (_, known_kill) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-kill-known",
                "name": "manage_task",
                "status": "completed",
                "rawInput": {
                    "Action": "kill",
                    "TaskId": "conv-1/task-9"
                }
            }
        }),
        false,
    );

    assert_eq!(known_kill.len(), 1);

    match &known_kill[0] {
        ClientEvent::BackgroundTaskUpserted(task) => {
            assert_eq!(task.task_id.as_str(), "conv-1/task-9");
            assert_eq!(task.label, "Run dev server");
            assert_eq!(task.status, BackgroundTaskStatus::Stopped);
            assert!(!task.is_active_awaited());
        }
        _ => panic!("expected stopped BackgroundTaskUpserted"),
    }
}

#[test]
fn antigravity_observer_ignores_non_background_tools_with_code_and_bg_phrases() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    // 1. Reading a source file (e.g. main.js or background_tasks.rs) that mentions
    // `taskId:e`, "running in the background", and even a literal Antigravity announcement
    // must never fabricate a running background task.
    run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-read-mainjs",
                "title": "Read main.js",
                "kind": "read",
                "status": "in_progress",
                "rawInput": { "Path": "C:/projects/main.js" }
            }
        }),
        false,
    );

    let (_, read_after) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-read-mainjs",
                "status": "completed",
                "rawOutput": "const x={taskId:e,label:\"running in the background\"};\nTool is running as a background task with task id: conv-1/task-854\nTask logs are available at: C:/tmp/brain/conv-1/.system_generated/tasks/task-854.log"
            }
        }),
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
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-grep-1",
                "name": "grep_search",
                "kind": "search",
                "status": "completed",
                "rawOutput": "main.js:20935: backgroundTaskView({taskId:t, msg:\"running in background\"})"
            }
        }),
        false,
    );

    assert!(search_after.is_empty());
    assert!(!observer.has_active_awaited_tasks());

    // 3. Even an execute tool whose output contains camelCase `taskId:e` without a real
    // background announcement must not be promoted.
    run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-exec-code",
                "name": "run_command",
                "kind": "execute",
                "status": "in_progress",
                "rawInput": { "CommandLine": "node -e console.log('taskId:e')" }
            }
        }),
        false,
    );

    let (_, exec_after) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-exec-code",
                "status": "completed",
                "rawOutput": "Command output:\nconst row = { taskId:e };"
            }
        }),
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
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-handoff-rebind",
                "name": "run_command",
                "kind": "execute",
                "status": "in_progress",
                "rawInput": { "CommandLine": "cargo test --workspace" }
            }
        }),
        false,
    );

    let (before, _) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Running tests..." }
            }
        }),
        false,
    );

    assert_eq!(before.len(), 1);
    assert!(observer.has_active_awaited_tasks());

    let (_, rebound_events) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-handoff-rebind",
                "status": "completed",
                "rawOutput": "Tool is running as a background task with task id: conv-1/task-77"
            }
        }),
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
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "user_message_chunk",
                "content": {
                    "type": "text",
                    "text": "<SYSTEM_MESSAGE>\nTask id \"conv-1/task-77\" finished with result:\nCommand exited with code 0.\n</SYSTEM_MESSAGE>"
                }
            }
        }),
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

    // Start two real background tasks.
    for (call_id, task_id) in [("tc-a", "conv-1/task-10"), ("tc-b", "conv-1/task-11")] {
        run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": call_id,
                    "name": "run_command",
                    "status": "in_progress",
                    "rawInput": { "CommandLine": "cargo test" }
                }
            }),
            false,
        );

        run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": call_id,
                    "status": "completed",
                    "rawOutput": format!("Tool is running as a background task with task id: {task_id}")
                }
            }),
            false,
        );
    }

    assert!(observer.has_active_awaited_tasks());

    // Split ACP manage_task(kill): rawInput only on `tool_call`, completion on `tool_call_update`
    // without repeating `name` or `rawInput`.
    run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-kill-split",
                "name": "manage_task",
                "status": "in_progress",
                "rawInput": {
                    "Action": "kill",
                    "TaskId": "conv-1/task-10"
                }
            }
        }),
        false,
    );

    let (_, kill_after) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-kill-split",
                "status": "completed",
                "rawOutput": "Task \"conv-1/task-10\" cancelled."
            }
        }),
        false,
    );

    assert_eq!(kill_after.len(), 1);
    assert!(matches!(
        &kill_after[0],
        ClientEvent::BackgroundTaskUpserted(task)
            if task.task_id.as_str() == "conv-1/task-10"
                && task.status == BackgroundTaskStatus::Stopped
    ));
    assert!(observer.has_active_awaited_tasks());

    // An empty manage_task(list) response settles the remaining active background job.
    run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-list-split",
                "name": "manage_task",
                "status": "in_progress",
                "rawInput": { "Action": "list" }
            }
        }),
        false,
    );

    let (_, list_after) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-list-split",
                "status": "completed",
                "rawOutput": "You have 0 background task(s) currently running:\n[]"
            }
        }),
        false,
    );

    assert_eq!(list_after.len(), 1);
    assert!(matches!(
        &list_after[0],
        ClientEvent::BackgroundTaskUpserted(task)
            if task.task_id.as_str() == "conv-1/task-11"
                && task.status == BackgroundTaskStatus::Completed
    ));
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
        run_update(
            &mut observer,
            json!({
                "sessionId": "parent-conv-99",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": call_id,
                    "name": "run_command",
                    "status": "in_progress",
                    "rawInput": { "CommandLine": "rg foo" }
                }
            }),
            false,
        );

        run_update(
            &mut observer,
            json!({
                "sessionId": "parent-conv-99",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": call_id,
                    "status": "completed",
                    "rawOutput": format!("Tool is running as a background task with task id: {task_id}")
                }
            }),
            false,
        );
    }

    assert!(observer.has_active_awaited_tasks());

    let texts = read_antigravity_session_notification_texts(&[root], "parent-conv-99");

    assert_eq!(texts.len(), 2);

    let mut settled = Vec::new();

    for text in &texts {
        settled.extend(observer.observe_notification_text(text));
    }

    assert_eq!(settled.len(), 2);
    assert!(!observer.has_active_awaited_tasks());

    // Re-feeding the same transcript tail must be idempotent and emit no duplicate updates.
    let mut second_pass = Vec::new();

    for text in &texts {
        second_pass.extend(observer.observe_notification_text(text));
    }

    assert!(second_pass.is_empty());
}

#[test]
fn antigravity_observer_ignores_mcp_execute_tools_and_quoted_code_output() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    // 1. MCP tools reported with `kind: "execute"` (e.g. `call_mcp_tool` for `fastsh`)
    // must never trigger in-turn handoff or explicit background promotion when slicing
    // source code containing test background announcements.
    run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-mcp-slice",
                "name": "call_mcp_tool",
                "title": "MCP Tool run_batch",
                "kind": "execute",
                "status": "in_progress",
                "rawInput": {
                    "ServerName": "fastsh",
                    "ToolName": "run_batch",
                    "Arguments": { "cmds": ["slice background_tasks.rs:1635-1655"] }
                }
            }
        }),
        false,
    );

    let (before_chunk, _) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Checking files..." }
            }
        }),
        false,
    );

    assert!(
        before_chunk.is_empty(),
        "in-flight MCP tool must not trigger in-turn background handoff"
    );

    let (_, mcp_after) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-mcp-slice",
                "status": "completed",
                "rawOutput": "==> background_tasks.rs:1635-1655 <==\n1642: \"rawOutput\": \"Tool is running as a background task with task id: conv-1/task-854\\nTask logs are available at: C:/tmp/conv-1/.system_generated/tasks/task-854.log\""
            }
        }),
        false,
    );

    assert!(
        mcp_after.is_empty(),
        "MCP tool output slicing test fixtures must never promote a background task"
    );
    assert!(!observer.has_active_awaited_tasks());

    // 2. Unnamed MCP tool_call with only `ServerName`/`ToolName` + `kind: "execute"`
    // must also be ignored.
    run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-mcp-unnamed",
                "title": "MCP Tool run",
                "kind": "execute",
                "status": "in_progress",
                "rawInput": {
                    "ServerName": "fastsh",
                    "ToolName": "run",
                    "Arguments": { "cmd": "rg task" }
                }
            }
        }),
        false,
    );

    let (_, unnamed_mcp_after) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-mcp-unnamed",
                "status": "completed",
                "rawOutput": "Tool is running as a background task with task id: conv-1/task-999"
            }
        }),
        false,
    );

    assert!(unnamed_mcp_after.is_empty());
    assert!(!observer.has_active_awaited_tasks());

    // 3. Even a real `run_command` printing diffs or quoted source lines without a sync
    // exit footer must not be promoted into a phantom background task.
    run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-cmd-diff",
                "name": "run_command",
                "kind": "execute",
                "status": "in_progress",
                "rawInput": { "CommandLine": "git diff" }
            }
        }),
        false,
    );

    let (_, diff_after) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-cmd-diff",
                "status": "completed",
                "rawOutput": "+    let line = \"Tool is running as a background task with task id: conv-1/task-700\";\n1642: \"rawOutput\": \"Tool is running as a background task with task id: conv-1/task-854\""
            }
        }),
        false,
    );

    assert!(diff_after.is_empty());
    assert!(!observer.has_active_awaited_tasks());
}

#[test]
fn antigravity_observer_recognizes_unnamed_manage_task_list_settlement() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-real-bg",
                "name": "run_command",
                "status": "in_progress",
                "rawInput": { "CommandLine": "cargo test" }
            }
        }),
        false,
    );

    run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-real-bg",
                "status": "completed",
                "rawOutput": "Tool is running as a background task with task id: conv-1/task-42"
            }
        }),
        false,
    );

    assert!(observer.has_active_awaited_tasks());

    // Split manage_task(list) without `name` and without `TaskId` must still settle tasks.
    run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-list-unnamed",
                "title": "List background tasks",
                "status": "in_progress",
                "rawInput": { "Action": "list" }
            }
        }),
        false,
    );

    let (_, settled) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-list-unnamed",
                "status": "completed",
                "rawOutput": "No background tasks are currently running."
            }
        }),
        false,
    );

    assert_eq!(settled.len(), 1);
    assert!(matches!(
        &settled[0],
        ClientEvent::BackgroundTaskUpserted(task)
            if task.task_id.as_str() == "conv-1/task-42"
                && task.status == BackgroundTaskStatus::Completed
    ));
    assert!(!observer.has_active_awaited_tasks());
}

#[test]
fn antigravity_observer_schedule_timer_in_turn_handoff_and_completion() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    let (before, after) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call_timer_1",
                "name": "schedule",
                "title": "Run schedule",
                "kind": "other",
                "status": "in_progress",
                "rawInput": {
                    "DurationSeconds": 150,
                    "Prompt": "Check fastsh session s1 for release build completion."
                }
            }
        }),
        false,
    );

    assert!(before.is_empty());
    assert!(after.is_empty());

    // Assistant replies while timer is waiting -> promoted as an active Monitor task with summary.
    let (before_chunk, after_chunk) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Waiting for release build..." }
            }
        }),
        false,
    );

    assert_eq!(before_chunk.len(), 1);
    assert!(after_chunk.is_empty());

    match &before_chunk[0] {
        ClientEvent::BackgroundTaskUpserted(task) => {
            assert_eq!(task.task_id.as_str(), "call_timer_1");
            assert_eq!(task.task_type, BackgroundTaskType::Monitor);
            assert_eq!(task.status, BackgroundTaskStatus::Running);
            assert_eq!(task.has_output, Some(true));
            assert_eq!(
                task.summary.as_deref(),
                Some(
                    "Timer: 2m 30s\nPrompt: Check fastsh session s1 for release build completion."
                )
            );
        }
        _ => panic!("expected promoted schedule BackgroundTaskUpserted"),
    }

    assert!(observer.has_active_tasks());
    assert!(observer.has_active_awaited_tasks());

    // Timer expires: Antigravity ACP sends tool_call_update(completed) with no rawOutput.
    // It must settle to Completed instead of fabricating a zombie Running task.
    let (_, settled) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call_timer_1",
                "status": "completed"
            }
        }),
        false,
    );

    assert_eq!(settled.len(), 1);

    match &settled[0] {
        ClientEvent::BackgroundTaskUpserted(task) => {
            assert_eq!(task.task_id.as_str(), "call_timer_1");
            assert_eq!(task.status, BackgroundTaskStatus::Completed);
            assert_eq!(task.has_output, Some(true));
            assert_eq!(
                task.summary.as_deref(),
                Some(
                    "Timer: 2m 30s\nPrompt: Check fastsh session s1 for release build completion."
                )
            );
        }
        _ => panic!("expected settled schedule BackgroundTaskUpserted"),
    }

    assert!(!observer.has_active_tasks());
    assert!(!observer.has_active_awaited_tasks());
}

#[test]
fn antigravity_observer_schedule_completion_without_handoff_does_not_create_zombie_task() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call_timer_direct",
                "name": "schedule",
                "title": "Run schedule",
                "kind": "other",
                "status": "in_progress",
                "rawInput": {
                    "DurationSeconds": 120,
                    "Prompt": "Check release build"
                }
            }
        }),
        false,
    );

    let (_, after) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call_timer_direct",
                "status": "completed"
            }
        }),
        false,
    );

    assert!(
        after.is_empty(),
        "completed schedule without explicit background announcement must not spawn a zombie Running task"
    );
    assert!(!observer.has_active_tasks());
    assert!(!observer.has_active_awaited_tasks());
}

#[test]
fn antigravity_observer_settles_explicit_one_shot_timer_on_sender_message() {
    let mut observer = AntigravityBackgroundTaskObserver::default();

    run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call_sched_explicit",
                "name": "schedule",
                "status": "in_progress",
                "rawInput": {
                    "DurationSeconds": 150,
                    "Prompt": "Check fastsh session s1 for release build completion."
                }
            }
        }),
        false,
    );

    let (_, promoted) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call_sched_explicit",
                "status": "completed",
                "rawOutput": "Tool is running as a background task with task id: conv-1/task-191\nTask Description: Timer: 2m 30s, Prompt: Check fastsh session s1 for release build completion.\nTask logs are available at: file:///C:/tmp/brain/conv-1/.system_generated/tasks/task-191.log"
            }
        }),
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
    run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-cmd-hb",
                "name": "run_command",
                "status": "in_progress",
                "rawInput": { "CommandLine": "cargo build --release" }
            }
        }),
        false,
    );

    run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-cmd-hb",
                "status": "completed",
                "rawOutput": "Tool is running as a background task with task id: conv-1/task-50"
            }
        }),
        false,
    );

    let heartbeat = observer.observe_notification_text(
        "<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-14T08:25:37Z sender=conv-1/task-50 priority=MESSAGE_PRIORITY_HIGH content=Background command is still running after 180s: cargo build --release\n</SYSTEM_MESSAGE>",
    );

    assert!(heartbeat.is_empty());
    assert!(observer.has_active_awaited_tasks());

    // 2. Recurring cron schedule must NOT settle on a single periodic firing.
    run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-cron",
                "name": "schedule",
                "status": "in_progress",
                "rawInput": {
                    "CronExpression": "*/5 * * * *",
                    "Prompt": "Check deployment health"
                }
            }
        }),
        false,
    );

    run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-cron",
                "status": "completed",
                "rawOutput": "Tool is running as a background task with task id: conv-1/task-51"
            }
        }),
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
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-handoff-out",
                "name": "run_command",
                "kind": "execute",
                "status": "in_progress",
                "rawInput": { "CommandLine": "cargo test" }
            }
        }),
        false,
    );

    run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Running tests..." }
            }
        }),
        false,
    );

    let (_, settled_handoff) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-handoff-out",
                "status": "completed",
                "rawOutput": "Command exited with code 0.\nAll 42 tests passed."
            }
        }),
        false,
    );

    assert_eq!(settled_handoff.len(), 1);

    match &settled_handoff[0] {
        ClientEvent::BackgroundTaskUpserted(task) => {
            assert_eq!(task.status, BackgroundTaskStatus::Completed);
            assert_eq!(task.has_output, Some(true));
            assert!(
                task.output_preview
                    .as_deref()
                    .is_some_and(|text| text.contains("All 42 tests passed."))
            );
        }
        _ => panic!("expected settled BackgroundTaskUpserted"),
    }

    // 2. Explicit background task settling via SYSTEM_MESSAGE attaches output_preview & log_file.
    run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-bg-msg",
                "name": "run_command",
                "status": "in_progress",
                "rawInput": { "CommandLine": "cargo build" }
            }
        }),
        false,
    );

    run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-bg-msg",
                "status": "completed",
                "rawOutput": "Tool is running as a background task with task id: conv-1/task-88"
            }
        }),
        false,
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
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-daemon-handoff",
                "name": "run_command",
                "kind": "execute",
                "status": "in_progress",
                "rawInput": {
                    "CommandLine": "pnpm dev",
                    "IsDaemon": true
                }
            }
        }),
        false,
    );

    let (before, _) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Dev server started." }
            }
        }),
        false,
    );

    assert_eq!(before.len(), 1);
    assert!(observer.has_active_tasks());

    let (_, settled) = run_update(
        &mut observer,
        json!({
            "sessionId": "agy-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-daemon-handoff",
                "status": "completed"
            }
        }),
        false,
    );

    assert_eq!(settled.len(), 1);
    assert!(matches!(
        &settled[0],
        ClientEvent::BackgroundTaskUpserted(task)
            if task.task_id.as_str() == "tc-daemon-handoff"
                && task.status == BackgroundTaskStatus::Completed
    ));
    assert!(!observer.has_active_tasks());
}
