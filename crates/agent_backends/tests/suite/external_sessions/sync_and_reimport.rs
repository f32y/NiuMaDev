use std::sync::Arc;
use std::{fs, slice};

use nmd_agent_core::time::now_ms;
use nmd_base::FieldUpdate;
use nmd_chat::external_sessions::{
    DEFAULT_MAX_FILES_PER_SOURCE, ExternalScanRootsOverride, import_external_chat,
    scan_external_chats_on_disk,
};
use nmd_protocol::provider::HarnessType;
use nmd_protocol::workspace::ChatLifecycle;
use nmd_storage::Database;
use nmd_storage::blob_store::BlobStore;
use nmd_storage::records::ChatRecordUpdate;
use serde_json::json;
use tempfile::TempDir;

use super::{claude_provider, sample_workspace, test_harnesses};

#[tokio::test]
async fn reimporting_closed_or_archived_chat_restores_without_duplicating() {
    let tmp = TempDir::new().expect("tempdir");
    let ws_dir = tmp.path().join("repo");
    let claude_dir = tmp.path().join("claude");
    fs::create_dir_all(&ws_dir).unwrap();
    fs::create_dir_all(claude_dir.join("projects").join("b")).unwrap();
    let file = claude_dir.join("projects").join("b").join("s-dedup.jsonl");

    fs::write(
        &file,
        json!({
            "type": "user",
            "timestamp": "2026-04-01T10:00:00Z",
            "cwd": ws_dir.to_string_lossy().to_string(),
            "message": { "content": "Hello dedup" }
        })
        .to_string(),
    )
    .unwrap();

    let harnesses = test_harnesses();
    let db = Database::open_in_memory().unwrap();
    let blobs = Arc::new(BlobStore::open(tmp.path().join("blobs")).unwrap());
    let workspace = sample_workspace(&ws_dir);
    let provider = claude_provider("p-claude", &claude_dir);

    let ws_seed = workspace.clone();
    let prov_seed = provider.clone();

    db.write(move |db| {
        db.upsert_workspace(&ws_seed, None)?;
        db.upsert_provider(&prov_seed, now_ms())
    })
    .await
    .unwrap();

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

    let (first, out1) = import_external_chat(
        harnesses.clone(),
        &db,
        Arc::clone(&blobs),
        workspace.clone(),
        provider.clone(),
        candidates[0].clone(),
    )
    .await
    .unwrap();
    assert!(!out1.already_existed);
    assert_eq!(first.lifecycle, ChatLifecycle::Closed);

    // Re-importing an already-closed chat deduplicates and keeps it closed.
    let (closed_again, out_closed) = import_external_chat(
        harnesses.clone(),
        &db,
        Arc::clone(&blobs),
        workspace.clone(),
        provider.clone(),
        candidates[0].clone(),
    )
    .await
    .unwrap();

    assert!(out_closed.already_existed);
    assert_eq!(out_closed.restored_from_lifecycle, None);
    assert_eq!(closed_again.chat_id, first.chat_id);
    assert_eq!(closed_again.lifecycle, ChatLifecycle::Closed);

    // Re-importing an archived chat restores it into history (Closed) without auto-opening.
    let first_id = first.chat_id.clone();

    db.write(move |db| {
        db.update_chat(
            &first_id,
            &ChatRecordUpdate {
                lifecycle: Some(ChatLifecycle::Archived),
                archived_at_ms: FieldUpdate::Set(now_ms()),
                ..Default::default()
            },
        )
    })
    .await
    .unwrap();

    let (second, out2) = import_external_chat(
        harnesses.clone(),
        &db,
        Arc::clone(&blobs),
        workspace.clone(),
        provider.clone(),
        candidates[0].clone(),
    )
    .await
    .unwrap();

    assert!(out2.already_existed);
    assert_eq!(out2.restored_from_lifecycle, Some(ChatLifecycle::Archived));
    assert_eq!(second.chat_id, first.chat_id);
    assert_eq!(second.lifecycle, ChatLifecycle::Closed);
    assert_eq!(second.archived_at_ms, None);

    // Re-importing an already-open chat preserves its Open lifecycle.
    let first_id = first.chat_id.clone();

    db.write(move |db| {
        db.update_chat(
            &first_id,
            &ChatRecordUpdate {
                lifecycle: Some(ChatLifecycle::Open),
                ..Default::default()
            },
        )
    })
    .await
    .unwrap();

    let (third, out3) = import_external_chat(
        harnesses,
        &db,
        Arc::clone(&blobs),
        workspace.clone(),
        provider.clone(),
        candidates[0].clone(),
    )
    .await
    .unwrap();

    assert!(out3.already_existed);
    assert_eq!(out3.restored_from_lifecycle, None);
    assert_eq!(third.chat_id, first.chat_id);
    assert_eq!(third.lifecycle, ChatLifecycle::Open);
}
