use std::sync::Arc;
use std::{fs, slice};

use nmd_agent_core::time::now_ms;
use nmd_base::id::ExternalChatId;
use nmd_chat::external_sessions::{
    DEFAULT_MAX_FILES_PER_SOURCE, ExternalScanRootsOverride, dismiss_chat_external_sync,
    import_external_chat, inspect_chat_external_sync, preview_external_chat_file,
    scan_external_chats_on_disk,
};
use nmd_protocol::chat::{ToolCallStatus, ToolCallType, TranscriptItem};
use nmd_protocol::provider::HarnessType;
use nmd_protocol::workspace::{ChatLifecycle, ExternalChatSource, ExternalChatSyncState};
use nmd_storage::Database;
use nmd_storage::blob_store::BlobStore;
use nmd_storage::records::ChatDeleteOptions;
use serde_json::json;
use tempfile::TempDir;

use super::{
    antigravity_provider, claude_provider, codex_provider, sample_workspace, test_harnesses,
    tiny_png_base64,
};

#[tokio::test]
async fn scans_previews_hydrates_and_syncs_claude_codex_and_antigravity() {
    let tmp = TempDir::new().expect("tempdir");
    let ws_dir = tmp.path().join("repo");
    let claude_dir = tmp.path().join("custom-claude");
    let codex_dir = tmp.path().join("custom-codex");
    let ag_dir = tmp.path().join("custom-ag");
    fs::create_dir_all(&ws_dir).unwrap();
    fs::create_dir_all(claude_dir.join("projects").join("bucket-a")).unwrap();
    fs::create_dir_all(codex_dir.join("sessions").join("2026")).unwrap();

    fs::create_dir_all(
        ag_dir
            .join("brain")
            .join("ag-conv-1")
            .join(".system_generated")
            .join("logs"),
    )
    .unwrap();

    fs::create_dir_all(ag_dir.join("conversations")).unwrap();
    let ws_str = ws_dir.to_string_lossy().to_string();

    // 1. Claude JSONL with custom-title, image, thinking, tool_use + tool_result.
    let claude_file = claude_dir
        .join("projects")
        .join("bucket-a")
        .join("claude-sess-1.jsonl");

    let claude_lines = [
        json!({
            "type": "user",
            "timestamp": "2026-04-01T10:00:00Z",
            "cwd": ws_str,
            "gitBranch": "main",
            "message": {
                "content": [
                    { "type": "text", "text": "<system-reminder>ignore</system-reminder>Inspect main.rs" },
                    { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": tiny_png_base64() } }
                ]
            }
        }),
        json!({
            "type": "assistant",
            "timestamp": "2026-04-01T10:00:05Z",
            "message": {
                "model": "claude-sonnet-4-5",
                "content": [
                    { "type": "thinking", "thinking": "Reading main.rs first" },
                    { "type": "tool_use", "id": "tu-1", "name": "Read", "input": { "file_path": "src/main.rs" } }
                ]
            }
        }),
        json!({
            "type": "user",
            "timestamp": "2026-04-01T10:00:06Z",
            "message": {
                "content": [
                    { "type": "tool_result", "tool_use_id": "tu-1", "content": "fn main() {}" }
                ]
            }
        }),
        json!({
            "type": "assistant",
            "timestamp": "2026-04-01T10:00:08Z",
            "message": {
                "content": [{ "type": "text", "text": "Done inspecting main.rs." }]
            }
        }),
        json!({
            "type": "custom-title",
            "customTitle": "Main Inspection"
        }),
    ];

    fs::write(
        &claude_file,
        claude_lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();

    // 2. Codex JSONL + session_index + subagent file (must be excluded).
    let codex_file = codex_dir
        .join("sessions")
        .join("2026")
        .join("rollout-2026-04-01T11-00-00-11111111-2222-3333-4444-555555555555.jsonl");

    let codex_lines = [
        json!({
            "type": "session_meta",
            "timestamp": "2026-04-01T11:00:00Z",
            "payload": { "id": "codex-sess-1", "cwd": ws_str, "git": { "branch": "feat/import" } }
        }),
        json!({
            "type": "turn_context",
            "timestamp": "2026-04-01T11:00:01Z",
            "payload": { "model": "gpt-5.3-codex" }
        }),
        json!({
            "type": "response_item",
            "timestamp": "2026-04-01T11:00:02Z",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "Run cargo test" }]
            }
        }),
        json!({
            "type": "response_item",
            "timestamp": "2026-04-01T11:00:03Z",
            "payload": {
                "type": "reasoning",
                "summary": [{ "text": "Checking workspace crates" }]
            }
        }),
        json!({
            "type": "response_item",
            "timestamp": "2026-04-01T11:00:04Z",
            "payload": {
                "type": "function_call",
                "call_id": "call-1",
                "name": "exec_command",
                "arguments": "{\"cmd\":\"cargo test\"}"
            }
        }),
        json!({
            "type": "response_item",
            "timestamp": "2026-04-01T11:00:05Z",
            "payload": {
                "type": "function_call_output",
                "call_id": "call-1",
                "output": "test result: ok."
            }
        }),
        json!({
            "type": "response_item",
            "timestamp": "2026-04-01T11:00:06Z",
            "payload": {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "All tests passed." }]
            }
        }),
    ];

    fs::write(
        &codex_file,
        codex_lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();

    fs::write(
        codex_dir.join("session_index.jsonl"),
        json!({ "id": "codex-sess-1", "thread_name": "Codex Test Run" }).to_string(),
    )
    .unwrap();

    let subagent_codex = codex_dir
        .join("sessions")
        .join("2026")
        .join("rollout-subagent.jsonl");

    fs::write(
        &subagent_codex,
        json!({
            "type": "session_meta",
            "payload": { "id": "codex-sub-1", "thread_source": "subagent", "cwd": ws_str }
        })
        .to_string(),
    )
    .unwrap();

    // 3. Antigravity JSONL with thought, functionCall + functionResponse, and .meta CWD.
    let ag_file = ag_dir
        .join("brain")
        .join("ag-conv-1")
        .join(".system_generated")
        .join("logs")
        .join("transcript_full.jsonl");

    let ag_lines = [
        json!({
            "role": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "timestamp": "2026-04-01T12:00:00Z",
            "text": "<USER_REQUEST>Refactor parser</USER_REQUEST>"
        }),
        json!({
            "role": "MODEL",
            "type": "PLANNER_RESPONSE",
            "timestamp": "2026-04-01T12:00:02Z",
            "parts": [
                { "thought": true, "text": "Let us inspect parser.rs" },
                { "functionCall": { "id": "ag-fc-1", "name": "read_file", "args": { "path": "src/parser.rs" } } }
            ]
        }),
        json!({
            "role": "USER",
            "type": "TOOL_RESPONSE",
            "timestamp": "2026-04-01T12:00:03Z",
            "parts": [
                { "functionResponse": { "id": "ag-fc-1", "response": { "output": "pub fn parse() {}" } } }
            ]
        }),
        json!({
            "role": "MODEL",
            "type": "PLANNER_RESPONSE",
            "timestamp": "2026-04-01T12:00:04Z",
            "parts": [{ "text": "Parser refactored cleanly." }]
        }),
    ];

    fs::write(
        &ag_file,
        ag_lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();

    fs::write(
        ag_dir.join("conversations").join("ag-conv-1.meta"),
        json!({ "cwd": ws_str }).to_string(),
    )
    .unwrap();

    let harnesses = test_harnesses();
    let db = Database::open_in_memory().expect("db");
    let blobs = Arc::new(BlobStore::open(tmp.path().join("blobs")).expect("blobs"));
    let workspace = sample_workspace(&ws_dir);

    let ws_clone = workspace.clone();
    db.write(move |db| db.upsert_workspace(&ws_clone, None))
        .await
        .unwrap();
    let p_claude = claude_provider("prov-claude", &claude_dir);
    let p_codex = codex_provider("prov-codex", &codex_dir);
    let p_ag = antigravity_provider("prov-ag");
    let providers = vec![p_claude.clone(), p_codex.clone(), p_ag.clone()];

    let providers_seed = providers.clone();

    db.write(move |db| {
        for provider in &providers_seed {
            db.upsert_provider(provider, now_ms())?;
        }
        Ok(())
    })
    .await
    .unwrap();

    let overrides = ExternalScanRootsOverride::new()
        .with_roots(HarnessType::Claude, vec![claude_dir.clone()])
        .with_roots(HarnessType::Codex, vec![codex_dir.clone()])
        .with_roots(HarnessType::Antigravity, vec![ag_dir.clone()]);

    let candidates = scan_external_chats_on_disk(
        harnesses.clone(),
        &db,
        &workspace,
        &providers,
        Some(&overrides),
        DEFAULT_MAX_FILES_PER_SOURCE,
    )
    .await;
    assert_eq!(candidates.len(), 3, "subagent must be skipped");
    assert!(candidates.iter().all(|c| c.cwd_matches_workspace));

    let claude_cand = candidates
        .iter()
        .find(|c| c.source == ExternalChatSource::Claude)
        .expect("claude candidate");
    assert_eq!(claude_cand.title, "Main Inspection");
    assert_eq!(claude_cand.git_branch.as_deref(), Some("main"));
    assert_eq!(claude_cand.model.as_deref(), Some("claude-sonnet-4-5"));

    let codex_cand = candidates
        .iter()
        .find(|c| c.source == ExternalChatSource::Codex)
        .expect("codex candidate");
    assert_eq!(codex_cand.title, "Codex Test Run");
    assert_eq!(codex_cand.git_branch.as_deref(), Some("feat/import"));
    let ag_cand = candidates
        .iter()
        .find(|c| c.source == ExternalChatSource::Antigravity)
        .expect("antigravity candidate");
    assert_eq!(ag_cand.title, "Refactor parser");

    // Preview Claude file.
    let preview = preview_external_chat_file(
        &harnesses,
        ExternalChatSource::Claude,
        &claude_cand.external_chat_id,
        &claude_file,
        10,
    )
    .expect("preview");
    assert_eq!(preview.messages.len(), 2);
    assert_eq!(preview.messages[0].text, "Inspect main.rs");

    // Import Claude session lazily into SQLite history (Closed) and verify hydrated items.
    let (record, outcome) = import_external_chat(
        harnesses.clone(),
        &db,
        Arc::clone(&blobs),
        workspace.clone(),
        p_claude.clone(),
        claude_cand.clone(),
    )
    .await
    .expect("import claude");

    assert!(!outcome.already_existed);
    assert_eq!(record.lifecycle, ChatLifecycle::Closed);
    assert_eq!(outcome.imported_item_count, 4);

    let rec_id = record.chat_id.clone();
    let stored_page = db
        .read(move |db| db.get_transcript_tail(&rec_id, 50))
        .await
        .unwrap();
    assert_eq!(stored_page.items.len(), 4);

    match &stored_page.items[0] {
        TranscriptItem::UserMessage(user) => {
            assert_eq!(user.text, "Inspect main.rs");
            assert_eq!(user.attachments.len(), 1);
        }
        other => panic!("expected user message, got {other:?}"),
    }

    match &stored_page.items[2] {
        TranscriptItem::ToolCall(tool) => {
            assert_eq!(tool.tool_type, ToolCallType::Read);
            assert_eq!(tool.status, ToolCallStatus::Completed);
            assert_eq!(tool.output_text.as_deref(), Some("fn main() {}"));
        }
        other => panic!("expected tool call, got {other:?}"),
    }

    // Import Antigravity and verify Thought + ToolCall reconstruction.
    let (ag_rec, _) = import_external_chat(
        harnesses.clone(),
        &db,
        Arc::clone(&blobs),
        workspace.clone(),
        p_ag.clone(),
        ag_cand.clone(),
    )
    .await
    .expect("ag");
    assert_eq!(ag_rec.lifecycle, ChatLifecycle::Closed);

    let ag_id = ag_rec.chat_id.clone();
    let ag_page = db
        .read(move |db| db.get_transcript_tail(&ag_id, 50))
        .await
        .unwrap();

    assert!(
        ag_page
            .items
            .iter()
            .any(|item| matches!(item, TranscriptItem::Thought(_)))
    );
    assert!(
        ag_page
            .items
            .iter()
            .any(|item| matches!(item, TranscriptItem::ToolCall(t) if t.output_text.as_deref() == Some("pub fn parse() {}")))
    );

    // External Sync: initially UpToDate, becomes Modified when external CLI appends to file.
    let initial_sync = inspect_chat_external_sync(&record, now_ms());
    assert_eq!(initial_sync.status, ExternalChatSyncState::UpToDate);
    let mut appended = fs::read_to_string(&claude_file).unwrap();
    appended.push('\n');

    appended.push_str(
        &json!({
            "type": "user",
            "timestamp": "2026-04-01T10:05:00Z",
            "message": { "content": "Follow-up from external terminal" }
        })
        .to_string(),
    );

    fs::write(&claude_file, appended).unwrap();
    let modified_sync = inspect_chat_external_sync(&record, now_ms());
    assert_eq!(modified_sync.status, ExternalChatSyncState::Modified);
    assert!(modified_sync.size_delta_bytes.unwrap_or(0) > 0);

    // Dismiss hides banner until file changes again.
    let dismissed = dismiss_chat_external_sync(&db, &record.chat_id)
        .await
        .unwrap()
        .expect("dismiss status");
    assert_eq!(dismissed.status, ExternalChatSyncState::UpToDate);

    // Deleting imported chat records tombstone and shows was_deleted on next scan.
    let del_chat_id = record.chat_id.clone();
    let del_kind = record.provider_type;
    let del_ext_id = record.external_chat_id.clone();

    db.write(move |db| {
        db.delete_chat(
            &del_chat_id,
            &ChatDeleteOptions {
                provider_type: Some(del_kind),
                external_chat_id: Some(del_ext_id),
                deleted_at_ms: Some(now_ms()),
            },
        )
    })
    .await
    .unwrap();

    let rescanned = scan_external_chats_on_disk(
        harnesses.clone(),
        &db,
        &workspace,
        &providers,
        Some(&overrides),
        DEFAULT_MAX_FILES_PER_SOURCE,
    )
    .await;

    let deleted_cand = rescanned
        .iter()
        .find(|c| c.external_chat_id == ExternalChatId::from("claude-sess-1"))
        .expect("rescanned claude");
    assert!(deleted_cand.was_deleted);
    assert!(!deleted_cand.already_imported);
    assert_eq!(deleted_cand.existing_lifecycle, None);

    // Re-importing clears the tombstone cleanly without opening the session.
    let (reimported_rec, reimported) = import_external_chat(
        harnesses,
        &db,
        Arc::clone(&blobs),
        workspace.clone(),
        p_claude.clone(),
        deleted_cand.clone(),
    )
    .await
    .expect("reimport");
    assert!(!reimported.already_existed);
    assert_eq!(reimported_rec.lifecycle, ChatLifecycle::Closed);

    let check_kind = p_claude.ty();
    let check_ext_id = deleted_cand.external_chat_id.clone();

    assert!(
        !db.read(move |db| db.is_chat_deleted(check_kind, &check_ext_id))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn large_file_head_tail_summary_parallel_scan_and_early_preview_work() {
    let tmp = TempDir::new().unwrap();
    let ws_dir = tmp.path().join("repo");
    let claude_dir = tmp.path().join("claude");
    let proj = claude_dir.join("projects").join("bucket");
    fs::create_dir_all(&ws_dir).unwrap();
    fs::create_dir_all(&proj).unwrap();
    let ws_str = ws_dir.to_string_lossy().to_string();

    // Build a > 512 KB Claude transcript with massive middle tool_result records
    // plus a tail custom-title and updated model.
    let big_file = proj.join("big-session.jsonl");
    let mut lines = Vec::new();

    lines.push(
        json!({
            "type": "user",
            "timestamp": "2026-04-01T10:00:00Z",
            "cwd": ws_str,
            "gitBranch": "perf/parallel-scan",
            "message": { "role": "user", "content": "Initial user prompt" }
        })
        .to_string(),
    );

    lines.push(
        json!({
            "type": "assistant",
            "timestamp": "2026-04-01T10:00:05Z",
            "message": {
                "role": "assistant",
                "model": "claude-sonnet-4-5",
                "content": [{ "type": "text", "text": "First reply" }]
            }
        })
        .to_string(),
    );

    let padding = "x".repeat(16 * 1024);

    for i in 0..40 {
        lines.push(
            json!({
                "type": "user",
                "timestamp": "2026-04-01T10:01:00Z",
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": format!("tool-{i}"),
                        "content": padding
                    }]
                }
            })
            .to_string(),
        );
    }

    lines.push(
        json!({
            "type": "assistant",
            "timestamp": "2026-04-01T10:15:00Z",
            "message": {
                "role": "assistant",
                "model": "claude-opus-4-6",
                "content": [{ "type": "text", "text": "Tail reply" }]
            }
        })
        .to_string(),
    );

    lines.push(
        json!({
            "type": "custom-title",
            "timestamp": "2026-04-01T10:16:00Z",
            "customTitle": "Renamed Large Session"
        })
        .to_string(),
    );

    fs::write(&big_file, format!("{}\n", lines.join("\n"))).unwrap();

    // Also seed 12 small sessions so parallel work-stealing spawns multiple workers.
    for idx in 0..12 {
        let small_file = proj.join(format!("small-{idx}.jsonl"));

        fs::write(
            &small_file,
            format!(
                "{}\n{}\n",
                json!({
                    "type": "user",
                    "timestamp": "2026-04-01T09:00:00Z",
                    "cwd": ws_str,
                    "message": { "role": "user", "content": format!("Small task {idx}") }
                }),
                json!({
                    "type": "assistant",
                    "timestamp": "2026-04-01T09:00:05Z",
                    "message": {
                        "role": "assistant",
                        "model": "claude-sonnet-4-6",
                        "content": [{ "type": "text", "text": format!("Done {idx}") }]
                    }
                })
            ),
        )
        .unwrap();
    }

    let harnesses = test_harnesses();
    let db = Database::open_in_memory().unwrap();
    let workspace = sample_workspace(&ws_dir);
    let provider = claude_provider("p-claude", &claude_dir);

    let overrides =
        ExternalScanRootsOverride::new().with_roots(HarnessType::Claude, vec![claude_dir.clone()]);

    let candidates = scan_external_chats_on_disk(
        harnesses.clone(),
        &db,
        &workspace,
        slice::from_ref(&provider),
        Some(&overrides),
        DEFAULT_MAX_FILES_PER_SOURCE,
    )
    .await;
    assert_eq!(candidates.len(), 13);

    let big = candidates
        .iter()
        .find(|c| c.external_chat_id.as_str() == "big-session")
        .expect("big session scanned");
    assert_eq!(big.title, "Renamed Large Session");
    assert_eq!(big.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(big.git_branch.as_deref(), Some("perf/parallel-scan"));
    assert!(big.cwd_matches_workspace);
    assert!(big.message_count.is_none());

    let small = candidates
        .iter()
        .find(|c| c.external_chat_id.as_str() == "small-0")
        .expect("small session scanned");
    assert_eq!(small.message_count, Some(2));

    // Preview early-exits cleanly after max_messages = 2 while still picking up tail title.
    let preview = preview_external_chat_file(
        &harnesses,
        ExternalChatSource::Claude,
        &ExternalChatId::from("big-session"),
        &big_file,
        2,
    )
    .expect("preview big session");
    assert_eq!(preview.messages.len(), 2);
    assert!(preview.truncated);
    assert_eq!(preview.title, "Renamed Large Session");
}
