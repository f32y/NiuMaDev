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
fn antigravity_launch_strips_boilerplate_and_diagnostics_resolves_bare_task_id() {
    use std::collections::BTreeMap;

    use nmd_agent_core::harness::HarnessDiagnostics;
    use nmd_base::id::BackgroundTaskId;
    use nmd_protocol::chat::BackgroundTask;

    use crate::antigravity::diagnostics::AntigravityDiagnostics;

    let mut h = ObserverHarness::for_session("conv-diag");
    let start_ev = h.start_bg("tc-bg-1", "cargo test", "conv-diag/task-318");
    assert_eq!(start_ev.len(), 1);

    match &start_ev[0] {
        ClientEvent::BackgroundTaskUpserted(task) => {
            assert_eq!(
                task.output_preview, None,
                "pure launch boilerplate must not pollute output_preview"
            );
        }
        _ => panic!("expected BackgroundTaskUpserted"),
    }

    let dir = tempfile::tempdir().expect("tempdir");

    let tasks_dir = dir
        .path()
        .join("brain")
        .join("conv-diag")
        .join(".system_generated")
        .join("tasks");
    fs::create_dir_all(&tasks_dir).expect("create tasks dir");
    let log_path = tasks_dir.join("task-318.log");
    fs::write(&log_path, "compiled ok\n").expect("write log");

    let mut env = BTreeMap::new();
    env.insert(
        "ANTIGRAVITY_HOME".to_string(),
        dir.path().to_string_lossy().into_owned(),
    );

    // 1. Bare single-segment task_id resolves via external_chat_id.
    let bare_task = BackgroundTask {
        task_id: BackgroundTaskId::from("task-318"),
        ..BackgroundTask::default()
    };
    let resolved_bare = AntigravityDiagnostics
        .resolve_background_task_log_blocking(&bare_task, Some("conv-diag"), &env)
        .expect("bare task_id resolves log");
    assert_eq!(resolved_bare, log_path);

    // 2. Full path output_file containing `.system_generated/tasks/...` also resolves cleanly.
    let path_task = BackgroundTask {
        task_id: BackgroundTaskId::from("opaque-id"),
        output_file: Some(
            "C:\\Projects\\Demo\\brain\\conv-diag\\.system_generated\\tasks\\task-318.log"
                .to_string(),
        ),
        ..BackgroundTask::default()
    };

    let resolved_path = AntigravityDiagnostics
        .resolve_background_task_log_blocking(&path_task, Some("conv-diag"), &env)
        .expect("full path output_file resolves log");
    assert_eq!(resolved_path, log_path);
}
