use std::{fs, slice};

use nmd_protocol::chat::TranscriptItem;
use nmd_protocol::workspace::ExternalChatSource;
use nmd_storage::Database;
use nmd_storage::blob_store::BlobStore;
use nmd_storage::external_db::{AntigravitySummaryRow, write_antigravity_summaries_db_for_test};
use serde_json::json;
use tempfile::TempDir;

use super::super::*;
use super::{antigravity_provider, sample_workspace};

#[tokio::test]
async fn antigravity_real_cli_schema_parses_source_title_cwd_and_skips_internal() {
    let tmp = TempDir::new().unwrap();
    let ws_dir = tmp.path().join("project-a");
    let ag_dir = tmp.path().join("antigravity-cli");

    let main_logs = ag_dir
        .join("brain")
        .join("ag-main-1")
        .join(".system_generated")
        .join("logs");

    let sub_logs = ag_dir
        .join("brain")
        .join("ag-sub-1")
        .join(".system_generated")
        .join("logs");

    let cache_dir = ag_dir.join("cache");
    fs::create_dir_all(&ws_dir).unwrap();
    fs::create_dir_all(&main_logs).unwrap();
    fs::create_dir_all(&sub_logs).unwrap();
    fs::create_dir_all(&cache_dir).unwrap();

    let ws_uri = format!(
        "file:///{}",
        ws_dir
            .to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches('/')
    );

    fs::write(
        cache_dir.join("conversation_metadata.json"),
        json!({
            "conversations": {
                "ag-main-1": {
                    "summary": {
                        "ID": "ag-main-1",
                        "Title": "Parallel Scan Optimization",
                        "WorkspaceURIs": [ws_uri, "file:///tmp/attachments"],
                        "Internal": false
                    },
                    "is_internal": false
                },
                "ag-sub-1": {
                    "summary": {
                        "ID": "ag-sub-1",
                        "Title": "Subagent Helper",
                        "Internal": true
                    },
                    "is_internal": true
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let main_transcript = [
        json!({
            "step_index": 0,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "created_at": "2026-04-12T10:00:00Z",
            "content": "<USER_REQUEST>\nSpeed up external scan\n</USER_REQUEST>"
        })
        .to_string(),
        json!({
            "step_index": 1,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "created_at": "2026-04-12T10:00:02Z",
            "model": "gemini-4-neon-high",
            "thinking": "Checking scanner bottlenecks",
            "tool_calls": [{ "name": "read_file", "args": { "Path": "service.rs" } }]
        })
        .to_string(),
        json!({
            "step_index": 2,
            "source": "MODEL",
            "type": "GENERIC",
            "created_at": "2026-04-12T10:00:03Z",
            "content": "file contents"
        })
        .to_string(),
        json!({
            "step_index": 3,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "created_at": "2026-04-12T10:00:05Z",
            "model": "gemini-4-neon-high",
            "content": "Parallel scanner is ready."
        })
        .to_string(),
    ]
    .join("\n");
    fs::write(main_logs.join("transcript.jsonl"), &main_transcript).unwrap();
    fs::write(main_logs.join("transcript_full.jsonl"), &main_transcript).unwrap();

    fs::write(sub_logs.join("transcript.jsonl"), &main_transcript).unwrap();

    let db = Database::open_in_memory().unwrap();
    let blobs = BlobStore::open(tmp.path().join("blobs")).unwrap();
    let workspace = sample_workspace(&ws_dir);
    let provider = antigravity_provider("p-ag");

    let overrides = ExternalScanRootsOverride {
        claude_dirs: Some(Vec::new()),
        codex_dirs: Some(Vec::new()),
        antigravity_dirs: Some(vec![ag_dir.clone()]),
    };

    let candidates = scan_external_chats_on_disk(
        &db,
        &workspace,
        slice::from_ref(&provider),
        Some(&overrides),
        DEFAULT_MAX_FILES_PER_SOURCE,
    )
    .await;

    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].external_chat_id.as_str(), "ag-main-1");
    assert_eq!(candidates[0].title, "Parallel Scan Optimization");
    assert_eq!(candidates[0].model.as_deref(), Some("gemini-4-neon-high"));
    assert!(candidates[0].cwd_matches_workspace);

    let hydrated = hydrate_external_chat_file(
        ExternalChatSource::Antigravity,
        &main_logs.join("transcript_full.jsonl"),
        &blobs,
    );

    assert!(
        hydrated
            .iter()
            .any(|item| matches!(item, TranscriptItem::UserMessage(_)))
    );
    assert!(
        hydrated
            .iter()
            .any(|item| matches!(item, TranscriptItem::Thought(_)))
    );
    assert!(
        hydrated
            .iter()
            .any(|item| matches!(item, TranscriptItem::ToolCall(_)))
    );
    assert!(
        hydrated
            .iter()
            .any(|item| matches!(item, TranscriptItem::AssistantMessage(_)))
    );
}

#[tokio::test]
async fn antigravity_desktop_summaries_db_enriches_brain_and_lists_pb_sessions() {
    let tmp = TempDir::new().unwrap();
    let ws_dir = tmp.path().join("desktop-ws");
    let desktop_root = tmp.path().join("antigravity");

    let brain_logs = desktop_root
        .join("brain")
        .join("desk-jsonl-1")
        .join(".system_generated")
        .join("logs");

    let sub_logs = desktop_root
        .join("brain")
        .join("desk-sub-1")
        .join(".system_generated")
        .join("logs");

    let convs_dir = desktop_root.join("conversations");
    fs::create_dir_all(&ws_dir).unwrap();
    fs::create_dir_all(&brain_logs).unwrap();
    fs::create_dir_all(&sub_logs).unwrap();
    fs::create_dir_all(&convs_dir).unwrap();

    let ws_uri = format!(
        "file:///{}",
        ws_dir
            .to_string_lossy()
            .replace('\\', "/")
            .replace(':', "%3A")
            .trim_start_matches('/')
    );
    let uris_json = json!([ws_uri]).to_string();

    write_antigravity_summaries_db_for_test(
        &desktop_root.join("conversation_summaries.db"),
        &[
            AntigravitySummaryRow {
                conversation_id: "desk-jsonl-1".to_string(),
                title: "Desktop JSONL Session".to_string(),
                preview: "Preview text".to_string(),
                step_count: 12,
                last_modified_time: "2026-04-12 10:00:00+00:00".to_string(),
                workspace_uris: uris_json.clone(),
                parent_conversation_id: String::new(),
                nesting_depth: 0,
            },
            AntigravitySummaryRow {
                conversation_id: "desk-sub-1".to_string(),
                title: "Subagent".to_string(),
                preview: "Internal helper".to_string(),
                step_count: 4,
                last_modified_time: "2026-04-12 10:01:00+00:00".to_string(),
                workspace_uris: uris_json.clone(),
                parent_conversation_id: "desk-jsonl-1".to_string(),
                nesting_depth: 1,
            },
            AntigravitySummaryRow {
                conversation_id: "desk-pb-1".to_string(),
                title: "Legacy Desktop PB Session".to_string(),
                preview: "Fix graphics memory tree".to_string(),
                step_count: 86,
                last_modified_time: "2026-04-11 08:30:00.500+00:00".to_string(),
                workspace_uris: uris_json.clone(),
                parent_conversation_id: String::new(),
                nesting_depth: 0,
            },
            // Ghost DB row with no .pb/.db file on disk must be skipped.
            AntigravitySummaryRow {
                conversation_id: "desk-ghost-1".to_string(),
                title: "Deleted Desktop Session".to_string(),
                preview: "Gone".to_string(),
                step_count: 10,
                last_modified_time: "2026-04-10 08:30:00+00:00".to_string(),
                workspace_uris: uris_json,
                parent_conversation_id: String::new(),
                nesting_depth: 0,
            },
        ],
    )
    .unwrap();

    let line = json!({
        "step_index": 0,
        "source": "USER_EXPLICIT",
        "type": "USER_INPUT",
        "created_at": "2026-04-12T10:00:00Z",
        "content": "<USER_REQUEST>\nDesktop prompt\n</USER_REQUEST>"
    })
    .to_string();
    fs::write(brain_logs.join("transcript.jsonl"), &line).unwrap();
    fs::write(sub_logs.join("transcript.jsonl"), &line).unwrap();
    fs::write(convs_dir.join("desk-pb-1.pb"), b"fake-pb-bytes").unwrap();

    let db = Database::open_in_memory().unwrap();
    let workspace = sample_workspace(&ws_dir);
    let provider = antigravity_provider("p-ag");

    let overrides = ExternalScanRootsOverride {
        claude_dirs: Some(Vec::new()),
        codex_dirs: Some(Vec::new()),
        antigravity_dirs: Some(vec![desktop_root.clone()]),
    };

    let candidates = scan_external_chats_on_disk(
        &db,
        &workspace,
        slice::from_ref(&provider),
        Some(&overrides),
        DEFAULT_MAX_FILES_PER_SOURCE,
    )
    .await;
    assert_eq!(candidates.len(), 2);

    let jsonl_cand = candidates
        .iter()
        .find(|c| c.external_chat_id.as_str() == "desk-jsonl-1")
        .expect("desktop jsonl session");
    assert_eq!(jsonl_cand.title, "Desktop JSONL Session");
    assert!(jsonl_cand.cwd_matches_workspace);
    assert!(jsonl_cand.file_path.is_some());

    let pb_cand = candidates
        .iter()
        .find(|c| c.external_chat_id.as_str() == "desk-pb-1")
        .expect("desktop pb-backed session");
    assert_eq!(pb_cand.title, "Legacy Desktop PB Session");
    assert!(pb_cand.cwd_matches_workspace);
    assert!(pb_cand.file_path.is_none());
    assert_eq!(pb_cand.message_count, Some(86));
}
