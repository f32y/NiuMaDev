use std::{fs, slice};

use nmd_chat::external_sessions::{
    DEFAULT_MAX_FILES_PER_SOURCE, ExternalScanRootsOverride, hydrate_external_chat_file,
    scan_external_chats_on_disk,
};
use nmd_protocol::chat::TranscriptItem;
use nmd_protocol::provider::HarnessType;
use nmd_protocol::workspace::ExternalChatSource;
use nmd_storage::Database;
use nmd_storage::blob_store::BlobStore;
use serde_json::json;
use tempfile::TempDir;

use super::{antigravity_provider, sample_workspace, test_harnesses};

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

    let harnesses = test_harnesses();
    let db = Database::open_in_memory().unwrap();
    let blobs = BlobStore::open(tmp.path().join("blobs")).unwrap();
    let workspace = sample_workspace(&ws_dir);
    let provider = antigravity_provider("p-ag");

    let overrides =
        ExternalScanRootsOverride::new().with_roots(HarnessType::Antigravity, vec![ag_dir.clone()]);

    let candidates = scan_external_chats_on_disk(
        harnesses.clone(),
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
        &harnesses,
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
