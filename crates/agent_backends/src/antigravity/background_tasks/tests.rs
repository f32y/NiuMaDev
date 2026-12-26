//! Unit tests for Antigravity ACP background task observation and parsing.

use std::fs;

use serde_json::{Map, json};
use tempfile::tempdir;

use super::*;
use crate::acp::normalize::normalize_session_update_params;

struct ObserverHarness {
    observer: AntigravityBackgroundTaskObserver,
    session_id: &'static str,
}

impl ObserverHarness {
    fn new() -> Self {
        Self::for_session("agy-1")
    }

    fn for_session(session_id: &'static str) -> Self {
        Self {
            observer: AntigravityBackgroundTaskObserver::default(),
            session_id,
        }
    }

    fn run(&mut self, update: Value) -> (Vec<ClientEvent>, Vec<ClientEvent>) {
        let payload = json!({ "sessionId": self.session_id, "update": update });
        let normalized = normalize_session_update_params(&payload);
        let update_obj = payload.get("update").and_then(Value::as_object).unwrap();
        self.observer
            .observe_session_update(update_obj, &normalized, false)
    }

    fn call(&mut self, id: &str, extra: Value) -> (Vec<ClientEvent>, Vec<ClientEvent>) {
        let mut base = Map::new();
        base.insert("sessionUpdate".into(), json!("tool_call"));
        base.insert("toolCallId".into(), json!(id));
        base.insert("status".into(), json!("in_progress"));
        self.run(merge_fields(base, extra))
    }

    fn update(
        &mut self,
        id: &str,
        status: &str,
        extra: Value,
    ) -> (Vec<ClientEvent>, Vec<ClientEvent>) {
        let mut base = Map::new();
        base.insert("sessionUpdate".into(), json!("tool_call_update"));
        base.insert("toolCallId".into(), json!(id));
        base.insert("status".into(), json!(status));
        self.run(merge_fields(base, extra))
    }

    fn complete(&mut self, id: &str, raw_output: &str) -> Vec<ClientEvent> {
        self.update(id, "completed", json!({ "rawOutput": raw_output }))
            .1
    }

    fn chunk(&mut self, kind: &str, text: &str) -> (Vec<ClientEvent>, Vec<ClientEvent>) {
        self.run(json!({ "sessionUpdate": kind, "content": { "type": "text", "text": text } }))
    }

    fn start_bg(&mut self, call_id: &str, cmd: &str, task_id: &str) -> Vec<ClientEvent> {
        self.call(
            call_id,
            json!({ "name": "run_command", "rawInput": { "CommandLine": cmd } }),
        );
        self.complete(call_id, &bg_announcement(task_id))
    }
}

fn merge_fields(mut base: Map<String, Value>, extra: Value) -> Value {
    if let Value::Object(map) = extra {
        base.extend(map);
    }
    Value::Object(base)
}

fn bg_announcement(task_id: &str) -> String {
    format!("Tool is running as a background task with task id: {task_id}")
}

fn sender_sys_msg(ts: &str, sender: &str, content: &str) -> String {
    format!(
        "<SYSTEM_MESSAGE>\n[Message] timestamp={ts} sender={sender} priority=MESSAGE_PRIORITY_HIGH content={content}\n</SYSTEM_MESSAGE>"
    )
}

fn expect_upsert(events: &[ClientEvent]) -> &BackgroundTask {
    assert_eq!(events.len(), 1);

    match &events[0] {
        ClientEvent::BackgroundTaskUpserted(task) => task,
        _ => panic!("expected BackgroundTaskUpserted"),
    }
}

struct IgnoredToolCase<'a> {
    call_id: &'a str,
    call_extra: Value,
    mid_chunk: Option<&'a str>,
    complete_output: Option<&'a str>,
    label: &'a str,
}

fn run_ignored_tool_cases(cases: &[IgnoredToolCase<'_>]) {
    let mut h = ObserverHarness::new();

    for case in cases {
        let (_, call_after) = h.call(case.call_id, case.call_extra.clone());
        assert!(call_after.is_empty(), "{}", case.label);

        if let Some(chunk) = case.mid_chunk {
            let (before_chunk, _) = h.chunk("agent_message_chunk", chunk);
            assert!(before_chunk.is_empty(), "mid chunk: {}", case.label);
        }

        if let Some(output) = case.complete_output {
            let after = h.complete(case.call_id, output);
            assert!(after.is_empty(), "completion: {}", case.label);
        }

        assert!(!h.observer.has_active_awaited_tasks(), "{}", case.label);
    }
}

#[test]
fn antigravity_observer_tracks_explicit_background_task_and_settlement() {
    let mut h = ObserverHarness::new();

    let (before, after) = h.call(
        "tc-1",
        json!({
            "name": "run_command",
            "title": "Run tests",
            "kind": "execute",
            "rawInput": { "CommandLine": "cargo test -p nmd_app", "toolSummary": "Run unit tests" }
        }),
    );
    assert!(before.is_empty() && after.is_empty());

    let after = h.complete(
        "tc-1",
        "Tool is running as a background task with task id: conv-1/task-854\nTask logs are available at: C:/tmp/brain/conv-1/.system_generated/tasks/task-854.log",
    );
    let task = expect_upsert(&after);
    assert_eq!(task.task_id.as_str(), "conv-1/task-854");
    assert_eq!(task.status, BackgroundTaskStatus::Running);
    assert_eq!(task.is_daemon, Some(false));
    assert!(task.is_active_awaited());
    assert_eq!(task.output_file.as_deref(), Some("task-854.log"));

    let (_, settled) = h.chunk(
        "user_message_chunk",
        "<SYSTEM_MESSAGE>\nTask id \"conv-1/task-854\" finished with result:\nDuration: 17s\nCommand exited with code 0.\n</SYSTEM_MESSAGE>",
    );
    let task = expect_upsert(&settled);
    assert_eq!(task.task_id.as_str(), "conv-1/task-854");
    assert_eq!(task.status, BackgroundTaskStatus::Completed);
    assert_eq!(task.exit_code, Some(0));
    assert!(!task.is_active_awaited());
}

#[test]
fn antigravity_observer_marks_daemons_and_skips_sync_exits() {
    let mut h = ObserverHarness::new();

    h.call(
        "tc-daemon",
        json!({
            "name": "run_command",
            "rawInput": { "CommandLine": "pnpm dev", "IsDaemon": true, "toolSummary": "Dev server" }
        }),
    );

    let after = h.complete("tc-daemon", &bg_announcement("conv-1/task-dev"));
    let task = expect_upsert(&after);
    assert_eq!(task.status, BackgroundTaskStatus::Running);
    assert_eq!(task.is_daemon, Some(true));
    assert!(!task.is_active_awaited());

    // Synchronous exit mentioning background text must not be promoted.
    h.call(
        "tc-sync",
        json!({ "name": "run_command", "rawInput": { "CommandLine": "cargo test" } }),
    );
    let sync_after = h.complete(
        "tc-sync",
        "Command exited with code 0.\nTest checked running as a background task.",
    );
    assert!(sync_after.is_empty());
}

#[test]
fn antigravity_observer_promotes_in_turn_handoff_before_assistant_chunk() {
    let mut h = ObserverHarness::new();

    h.call(
        "tc-handoff",
        json!({
            "name": "run_command",
            "title": "Run full suite",
            "kind": "execute",
            "rawInput": { "CommandLine": "cargo test --workspace" }
        }),
    );

    let (before, after) = h.chunk("agent_message_chunk", "Waiting for tests to finish...");
    assert!(after.is_empty());
    let task = expect_upsert(&before);
    assert_eq!(task.task_id.as_str(), "tc-handoff");
    assert_eq!(task.status, BackgroundTaskStatus::Running);
    assert!(task.is_active_awaited());

    let settled = h.complete("tc-handoff", "Command exited with code 0.");
    let task = expect_upsert(&settled);
    assert_eq!(task.task_id.as_str(), "tc-handoff");
    assert_eq!(task.status, BackgroundTaskStatus::Completed);
    assert!(!task.is_active_awaited());
}

#[test]
fn antigravity_observer_only_settles_known_tasks_on_manage_task_kill() {
    let mut h = ObserverHarness::new();

    // Killing an unknown task ID must not fabricate a synthetic transcript card.
    let (_, unknown_kill) = h.update(
        "tc-kill-unknown",
        "completed",
        json!({
            "name": "manage_task",
            "rawInput": { "Action": "kill", "TaskId": "4f49a5b0-b8a8-448d-be58-9f3ff146c3b8/task-2" }
        }),
    );
    assert!(unknown_kill.is_empty());

    // Killing a tracked background task updates its status while preserving its label.
    h.call(
        "tc-bg",
        json!({
            "name": "run_command",
            "rawInput": { "CommandLine": "pnpm dev", "toolSummary": "Run dev server" }
        }),
    );

    assert_eq!(
        h.complete("tc-bg", &bg_announcement("conv-1/task-9")).len(),
        1
    );

    let (_, known_kill) = h.update(
        "tc-kill-known",
        "completed",
        json!({
            "name": "manage_task",
            "rawInput": { "Action": "kill", "TaskId": "conv-1/task-9" }
        }),
    );
    let task = expect_upsert(&known_kill);

    assert_eq!(task.task_id.as_str(), "conv-1/task-9");
    assert_eq!(task.label, "Run dev server");
    assert_eq!(task.status, BackgroundTaskStatus::Stopped);
    assert!(!task.is_active_awaited());
}

#[test]
fn antigravity_observer_ignores_non_background_tools_with_code_and_bg_phrases() {
    run_ignored_tool_cases(&[
        IgnoredToolCase {
            call_id: "tc-read-mainjs",
            call_extra: json!({
                "title": "Read main.js",
                "kind": "read",
                "rawInput": { "Path": "C:/projects/main.js" }
            }),
            mid_chunk: None,
            complete_output: Some(
                "const x={taskId:e,label:\"running in the background\"};\nTool is running as a background task with task id: conv-1/task-854\nTask logs are available at: C:/tmp/brain/conv-1/.system_generated/tasks/task-854.log",
            ),
            label: "read_file output must never be promoted into a background task",
        },
        IgnoredToolCase {
            call_id: "tc-grep-1",
            call_extra: json!({
                "name": "grep_search",
                "kind": "search",
                "status": "completed",
                "rawOutput": "main.js:20935: backgroundTaskView({taskId:t, msg:\"running in background\"})"
            }),
            mid_chunk: None,
            complete_output: None,
            label: "search/grep mentioning taskId or background text must be ignored",
        },
        IgnoredToolCase {
            call_id: "tc-exec-code",
            call_extra: json!({
                "name": "run_command",
                "kind": "execute",
                "rawInput": { "CommandLine": "node -e console.log('taskId:e')" }
            }),
            mid_chunk: None,
            complete_output: Some("Command output:\nconst row = { taskId:e };"),
            label: "execute tool printing camelCase taskId without announcement must be ignored",
        },
    ]);
}

#[test]
fn antigravity_observer_rebinds_in_turn_handoff_to_canonical_task_id() {
    let mut h = ObserverHarness::new();

    h.call(
        "tc-handoff-rebind",
        json!({
            "name": "run_command",
            "kind": "execute",
            "rawInput": { "CommandLine": "cargo test --workspace" }
        }),
    );

    let (before, _) = h.chunk("agent_message_chunk", "Running tests...");
    assert_eq!(before.len(), 1);
    assert!(h.observer.has_active_awaited_tasks());

    let rebound_events = h.complete("tc-handoff-rebind", &bg_announcement("conv-1/task-77"));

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

    let (_, settled) = h.chunk(
        "user_message_chunk",
        "<SYSTEM_MESSAGE>\nTask id \"conv-1/task-77\" finished with result:\nCommand exited with code 0.\n</SYSTEM_MESSAGE>",
    );
    assert_eq!(settled.len(), 1);
    assert!(
        !h.observer.has_active_awaited_tasks(),
        "old provisional tool_call_id must not remain orphaned as an active background task"
    );
}

#[test]
fn antigravity_observer_tracks_split_manage_task_kill_and_list() {
    let mut h = ObserverHarness::new();

    for (call_id, task_id) in [("tc-a", "conv-1/task-10"), ("tc-b", "conv-1/task-11")] {
        h.start_bg(call_id, "cargo test", task_id);
    }

    assert!(h.observer.has_active_awaited_tasks());

    // Split ACP manage_task(kill) and empty manage_task(list) settle tracked tasks.
    for (call_id, call_extra, output, exp_id, exp_status, still_awaited) in [
        (
            "tc-kill-split",
            json!({ "name": "manage_task", "rawInput": { "Action": "kill", "TaskId": "conv-1/task-10" } }),
            "Task \"conv-1/task-10\" cancelled.",
            "conv-1/task-10",
            BackgroundTaskStatus::Stopped,
            true,
        ),
        (
            "tc-list-split",
            json!({ "name": "manage_task", "rawInput": { "Action": "list" } }),
            "You have 0 background task(s) currently running:\n[]",
            "conv-1/task-11",
            BackgroundTaskStatus::Completed,
            false,
        ),
    ] {
        h.call(call_id, call_extra);
        let after = h.complete(call_id, output);
        let task = expect_upsert(&after);
        assert_eq!(task.task_id.as_str(), exp_id);
        assert_eq!(task.status, exp_status);
        assert_eq!(h.observer.has_active_awaited_tasks(), still_awaited);
    }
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

    let mut h = ObserverHarness::for_session("parent-conv-99");

    for (call_id, task_id) in [
        ("tc-2", "parent-conv-99/task-2"),
        ("tc-3", "parent-conv-99/task-3"),
    ] {
        h.start_bg(call_id, "rg foo", task_id);
    }

    assert!(h.observer.has_active_awaited_tasks());

    let texts = read_antigravity_session_notification_texts(&[root], "parent-conv-99");
    assert_eq!(texts.len(), 2);

    let settled: Vec<_> = texts
        .iter()
        .flat_map(|text| h.observer.observe_notification_text(text))
        .collect();
    assert_eq!(settled.len(), 2);
    assert!(!h.observer.has_active_awaited_tasks());

    // Re-feeding the same transcript tail must be idempotent and emit no duplicate updates.
    let second_pass: Vec<_> = texts
        .iter()
        .flat_map(|text| h.observer.observe_notification_text(text))
        .collect();
    assert!(second_pass.is_empty());
}

#[test]
fn antigravity_observer_ignores_mcp_execute_tools_and_quoted_code_output() {
    run_ignored_tool_cases(&[
        IgnoredToolCase {
            call_id: "tc-mcp-slice",
            call_extra: json!({
                "name": "call_mcp_tool",
                "title": "MCP Tool run_batch",
                "kind": "execute",
                "rawInput": {
                    "ServerName": "fastsh",
                    "ToolName": "run_batch",
                    "Arguments": { "cmds": ["slice background_tasks.rs:1635-1655"] }
                }
            }),
            mid_chunk: Some("Checking files..."),
            complete_output: Some(
                "==> background_tasks.rs:1635-1655 <==\n1642: \"rawOutput\": \"Tool is running as a background task with task id: conv-1/task-854\\nTask logs are available at: C:/tmp/conv-1/.system_generated/tasks/task-854.log\"",
            ),
            label: "MCP execute tool slicing test fixtures must never handoff or promote",
        },
        IgnoredToolCase {
            call_id: "tc-mcp-unnamed",
            call_extra: json!({
                "title": "MCP Tool run",
                "kind": "execute",
                "rawInput": {
                    "ServerName": "fastsh",
                    "ToolName": "run",
                    "Arguments": { "cmd": "rg task" }
                }
            }),
            mid_chunk: None,
            complete_output: Some(
                "Tool is running as a background task with task id: conv-1/task-999",
            ),
            label: "unnamed MCP tool with ServerName/ToolName must never promote",
        },
        IgnoredToolCase {
            call_id: "tc-cmd-diff",
            call_extra: json!({
                "name": "run_command",
                "kind": "execute",
                "rawInput": { "CommandLine": "git diff" }
            }),
            mid_chunk: None,
            complete_output: Some(
                "+    let line = \"Tool is running as a background task with task id: conv-1/task-700\";\n1642: \"rawOutput\": \"Tool is running as a background task with task id: conv-1/task-854\"",
            ),
            label: "run_command printing diffs or quoted source lines must never promote",
        },
    ]);
}

#[test]
fn antigravity_observer_recognizes_unnamed_manage_task_list_settlement() {
    let mut h = ObserverHarness::new();
    h.start_bg("tc-real-bg", "cargo test", "conv-1/task-42");
    assert!(h.observer.has_active_awaited_tasks());

    // Split manage_task(list) without `name` and without `TaskId` must still settle tasks.
    h.call(
        "tc-list-unnamed",
        json!({ "title": "List background tasks", "rawInput": { "Action": "list" } }),
    );
    let settled = h.complete(
        "tc-list-unnamed",
        "No background tasks are currently running.",
    );
    let task = expect_upsert(&settled);
    assert_eq!(task.task_id.as_str(), "conv-1/task-42");
    assert_eq!(task.status, BackgroundTaskStatus::Completed);
    assert!(!h.observer.has_active_awaited_tasks());
}

#[test]
fn antigravity_observer_schedule_timer_in_turn_handoff_and_completion() {
    let mut h = ObserverHarness::new();

    let (before, after) = h.call(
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
    );
    assert!(before.is_empty() && after.is_empty());

    let (before_chunk, after_chunk) =
        h.chunk("agent_message_chunk", "Waiting for release build...");
    assert!(after_chunk.is_empty());

    let expected_summary =
        Some("Timer: 2m 30s\nPrompt: Check fastsh session s1 for release build completion.");
    let task = expect_upsert(&before_chunk);
    assert_eq!(task.task_id.as_str(), "call_timer_1");
    assert_eq!(task.task_type, BackgroundTaskType::Monitor);
    assert_eq!(task.status, BackgroundTaskStatus::Running);
    assert_eq!(task.has_output, Some(true));
    assert_eq!(task.summary.as_deref(), expected_summary);
    assert!(h.observer.has_active_tasks() && h.observer.has_active_awaited_tasks());

    // Timer expires: completed update with no rawOutput must settle instead of spawning a zombie.
    let (_, settled) = h.update("call_timer_1", "completed", json!({}));
    let task = expect_upsert(&settled);
    assert_eq!(task.task_id.as_str(), "call_timer_1");
    assert_eq!(task.status, BackgroundTaskStatus::Completed);
    assert_eq!(task.has_output, Some(true));
    assert_eq!(task.summary.as_deref(), expected_summary);
    assert!(!h.observer.has_active_tasks() && !h.observer.has_active_awaited_tasks());
}

#[test]
fn antigravity_observer_schedule_completion_without_handoff_does_not_create_zombie_task() {
    let mut h = ObserverHarness::new();

    h.call(
        "call_timer_direct",
        json!({
            "name": "schedule",
            "title": "Run schedule",
            "kind": "other",
            "rawInput": { "DurationSeconds": 120, "Prompt": "Check release build" }
        }),
    );

    let (_, after) = h.update("call_timer_direct", "completed", json!({}));
    assert!(
        after.is_empty(),
        "completed schedule without background announcement must not spawn a zombie Running task"
    );
    assert!(!h.observer.has_active_tasks() && !h.observer.has_active_awaited_tasks());
}

#[test]
fn antigravity_observer_settles_explicit_one_shot_timer_on_sender_message() {
    let mut h = ObserverHarness::new();

    h.call(
        "call_sched_explicit",
        json!({
            "name": "schedule",
            "rawInput": {
                "DurationSeconds": 150,
                "Prompt": "Check fastsh session s1 for release build completion."
            }
        }),
    );

    let promoted = h.complete(
        "call_sched_explicit",
        "Tool is running as a background task with task id: conv-1/task-191\nTask Description: Timer: 2m 30s, Prompt: Check fastsh session s1 for release build completion.\nTask logs are available at: file:///C:/tmp/brain/conv-1/.system_generated/tasks/task-191.log",
    );
    assert_eq!(promoted.len(), 1);
    assert!(h.observer.has_active_tasks());

    let msg = sender_sys_msg(
        "2026-12-14T08:25:37Z",
        "conv-1/task-191",
        "Check fastsh session s1 for release build completion.",
    );
    let settled = h.observer.observe_notification_text(&msg);

    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].task_id.as_str(), "conv-1/task-191");
    assert_eq!(settled[0].status, BackgroundTaskStatus::Completed);
    assert_eq!(
        settled[0].output_preview.as_deref(),
        Some("Check fastsh session s1 for release build completion.")
    );
    assert_eq!(settled[0].has_output, Some(true));
    assert!(!h.observer.has_active_tasks());
}

#[test]
fn antigravity_observer_ignores_still_running_and_recurring_cron_sender_messages() {
    let mut h = ObserverHarness::new();

    for (call_id, call_extra, task_id, ts, content, check_awaited) in [
        (
            "tc-cmd-hb",
            json!({ "name": "run_command", "rawInput": { "CommandLine": "cargo build --release" } }),
            "conv-1/task-50",
            "2026-12-14T08:25:37Z",
            "Background command is still running after 180s: cargo build --release",
            true,
        ),
        (
            "tc-cron",
            json!({
                "name": "schedule",
                "rawInput": { "CronExpression": "*/5 * * * *", "Prompt": "Check deployment health" }
            }),
            "conv-1/task-51",
            "2026-12-14T08:30:00Z",
            "Check deployment health",
            false,
        ),
    ] {
        h.call(call_id, call_extra);
        h.complete(call_id, &bg_announcement(task_id));
        let msg = sender_sys_msg(ts, task_id, content);
        assert!(h.observer.observe_notification_text(&msg).is_empty());

        if check_awaited {
            assert!(h.observer.has_active_awaited_tasks());
        } else {
            assert!(h.observer.has_active_tasks());
        }
    }
}

#[test]
fn antigravity_observer_preserves_output_and_log_file_on_settlement() {
    let mut h = ObserverHarness::new();

    // 1. In-turn handoff command settling via tool_call_update preserves output_preview.
    h.call(
        "tc-handoff-out",
        json!({ "name": "run_command", "kind": "execute", "rawInput": { "CommandLine": "cargo test" } }),
    );
    h.chunk("agent_message_chunk", "Running tests...");

    let settled_handoff = h.complete(
        "tc-handoff-out",
        "Command exited with code 0.\nAll 42 tests passed.",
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
    h.start_bg("tc-bg-msg", "cargo build", "conv-1/task-88");

    let msg = sender_sys_msg(
        "2026-12-14T08:30:00Z",
        "conv-1/task-88",
        "Task id \"conv-1/task-88\" finished with result:\nDuration: 12s\nCommand exited with code 0.\n\nCommand output:\nBuild succeeded\nLog: file:///C:/tmp/brain/conv-1/.system_generated/tasks/task-88.log",
    );
    let settled_msg = h.observer.observe_notification_text(&msg);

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
    let mut h = ObserverHarness::new();

    h.call(
        "tc-daemon-handoff",
        json!({
            "name": "run_command",
            "kind": "execute",
            "rawInput": { "CommandLine": "pnpm dev", "IsDaemon": true }
        }),
    );

    let (before, _) = h.chunk("agent_message_chunk", "Dev server started.");
    assert_eq!(before.len(), 1);
    assert!(h.observer.has_active_tasks());

    let (_, settled) = h.update("tc-daemon-handoff", "completed", json!({}));
    let task = expect_upsert(&settled);
    assert_eq!(task.task_id.as_str(), "tc-daemon-handoff");
    assert_eq!(task.status, BackgroundTaskStatus::Completed);
    assert!(!h.observer.has_active_tasks());
}
