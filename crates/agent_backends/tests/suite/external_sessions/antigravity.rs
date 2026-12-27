use std::path::Path;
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
use rusqlite::{Connection, params};
use serde_json::json;
use tempfile::TempDir;

use super::{antigravity_provider, sample_workspace, test_harnesses};

struct AntigravitySummarySeed {
    conversation_id: &'static str,
    title: &'static str,
    preview: &'static str,
    step_count: i64,
    last_modified_time: &'static str,
    workspace_uris: String,
    parent_conversation_id: &'static str,
    nesting_depth: i64,
}

fn write_antigravity_summaries_db(db_path: &Path, rows: &[AntigravitySummarySeed]) {
    let conn = Connection::open(db_path).expect("open summaries sqlite");

    conn.execute_batch(
        "CREATE TABLE conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            title TEXT,
            preview TEXT,
            step_count INTEGER,
            last_modified_time TEXT,
            workspace_uris TEXT,
            parent_conversation_id TEXT,
            nesting_depth INTEGER
        );",
    )
    .expect("create conversation_summaries table");

    for row in rows {
        conn.execute(
            "INSERT INTO conversation_summaries (
                conversation_id, title, preview, step_count, last_modified_time,
                workspace_uris, parent_conversation_id, nesting_depth
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                row.conversation_id,
                row.title,
                row.preview,
                row.step_count,
                row.last_modified_time,
                row.workspace_uris,
                row.parent_conversation_id,
                row.nesting_depth,
            ],
        )
        .expect("insert summary row");
    }
}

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

    write_antigravity_summaries_db(
        &desktop_root.join("conversation_summaries.db"),
        &[
            AntigravitySummarySeed {
                conversation_id: "desk-jsonl-1",
                title: "Desktop JSONL Session",
                preview: "Preview text",
                step_count: 12,
                last_modified_time: "2026-04-12 10:00:00+00:00",
                workspace_uris: uris_json.clone(),
                parent_conversation_id: "",
                nesting_depth: 0,
            },
            AntigravitySummarySeed {
                conversation_id: "desk-sub-1",
                title: "Subagent",
                preview: "Internal helper",
                step_count: 4,
                last_modified_time: "2026-04-12 10:01:00+00:00",
                workspace_uris: uris_json.clone(),
                parent_conversation_id: "desk-jsonl-1",
                nesting_depth: 1,
            },
            AntigravitySummarySeed {
                conversation_id: "desk-pb-1",
                title: "Legacy Desktop PB Session",
                preview: "Fix graphics memory tree",
                step_count: 86,
                last_modified_time: "2026-04-11 08:30:00.500+00:00",
                workspace_uris: uris_json.clone(),
                parent_conversation_id: "",
                nesting_depth: 0,
            },
            // Ghost DB row with no .pb/.db file on disk must be skipped.
            AntigravitySummarySeed {
                conversation_id: "desk-ghost-1",
                title: "Deleted Desktop Session",
                preview: "Gone",
                step_count: 10,
                last_modified_time: "2026-04-10 08:30:00+00:00",
                workspace_uris: uris_json,
                parent_conversation_id: "",
                nesting_depth: 0,
            },
        ],
    );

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

    let harnesses = test_harnesses();
    let db = Database::open_in_memory().unwrap();
    let workspace = sample_workspace(&ws_dir);
    let provider = antigravity_provider("p-ag");

    let overrides = ExternalScanRootsOverride::new()
        .with_roots(HarnessType::Antigravity, vec![desktop_root.clone()]);

    let candidates = scan_external_chats_on_disk(
        harnesses,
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
