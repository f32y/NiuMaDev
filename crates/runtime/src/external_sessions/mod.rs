pub use jsonl::read_file_watermark;
pub use paths::{
    ExternalScanRootsOverride, ResolvedScanRoot, file_uri_to_local_path, is_path_in_workspace,
    normalize_path_for_compare,
};
pub use service::{
    DEFAULT_MAX_FILES_PER_SOURCE, DEFAULT_PREVIEW_MAX_MESSAGES, DiscoveredRemoteChat,
    ExternalScanCacheUpdates, ExternalScanDbSnapshot, MAX_PREVIEW_MESSAGES,
    PreparedExternalChatImport, commit_external_scan_cache_updates, commit_prepared_external_chat,
    hydrate_external_chat_file, import_external_chat, load_external_scan_db_snapshot,
    merge_remote_external_chats, prepare_external_chat_import, preview_external_chat_file,
    resolve_resume_cwd, run_parallel_external_disk_scan, scan_external_chats_on_disk,
};
pub use sync::{
    EXTERNAL_WATERMARK_FOLLOWUP_MS, EXTERNAL_WATERMARK_SECONDARY_FOLLOWUP_MS,
    LOCAL_WRITE_SUPPRESSION_MS, build_local_activity_sync_status, dismiss_chat_external_sync,
    inspect_chat_external_sync, refresh_chat_sync_watermark,
    refresh_chat_sync_watermark_if_changed,
};

pub(crate) mod antigravity;
pub(crate) mod claude;
pub(crate) mod codex;
pub(crate) mod images;
pub(crate) mod jsonl;
pub(crate) mod paths;
pub(crate) mod service;
pub(crate) mod sync;

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::{fs, slice};

    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use nmd_protocol::chat::{ToolCallKind, ToolCallStatus, TranscriptItem};
    use nmd_protocol::id::{ExternalChatId, ProviderId, WorkspaceId};
    use nmd_protocol::provider::{
        AntigravityProviderOptions, ClaudeProviderOptions, CodexProviderOptions, ProviderConfig,
        ProviderOptions,
    };
    use nmd_protocol::workspace::{
        ChatLifecycle, ExternalChatSource, ExternalChatSyncState, WorkspaceConfig,
    };
    use nmd_storage::Database;
    use nmd_storage::blob_store::BlobStore;
    use nmd_storage::records::{ChatDeleteOptions, ChatRecordPatch};
    use rusqlite::{Connection, params};
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;
    use crate::time::now_ms;

    fn sample_workspace(root: &Path) -> WorkspaceConfig {
        WorkspaceConfig {
            id: WorkspaceId::from("ws-1"),
            name: "Demo".to_string(),
            root_path: root.to_string_lossy().to_string(),
            additional_dirs: Vec::new(),
            trust_policy: None,
            default_provider_id: None,
            temporary: false,
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        }
    }

    fn claude_provider(id: &str, config_dir: &Path) -> ProviderConfig {
        ProviderConfig {
            id: ProviderId::from(id),
            name: "Claude".to_string(),
            icon: "claude".to_string(),
            accent_color: None,
            enabled: true,
            is_builtin: true,
            options: ProviderOptions::Claude(ClaudeProviderOptions {
                binary_path: String::new(),
                config_dir: config_dir.to_string_lossy().to_string(),
                allow_bypass_permissions: true,
                extra_args: Vec::new(),
                debug_log: false,
                custom_api: None,
            }),
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: 0,
        }
    }

    fn codex_provider(id: &str, home_path: &Path) -> ProviderConfig {
        ProviderConfig {
            id: ProviderId::from(id),
            name: "Codex".to_string(),
            icon: "codex".to_string(),
            accent_color: None,
            enabled: true,
            is_builtin: true,
            options: ProviderOptions::Codex(CodexProviderOptions {
                binary_path: String::new(),
                home_path: home_path.to_string_lossy().to_string(),
                allow_bypass_permissions: true,
                extra_args: Vec::new(),
                debug_log: false,
                custom_api: None,
            }),
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: 1,
        }
    }

    fn antigravity_provider(id: &str) -> ProviderConfig {
        ProviderConfig {
            id: ProviderId::from(id),
            name: "Antigravity".to_string(),
            icon: "antigravity".to_string(),
            accent_color: None,
            enabled: true,
            is_builtin: true,
            options: ProviderOptions::Antigravity(AntigravityProviderOptions {
                binary_path: String::new(),
                allow_bypass_permissions: true,
                auto_allow_mcp_in_auto_mode: false,
                extra_args: Vec::new(),
                debug_log: false,
                custom_api: None,
            }),
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: 2,
        }
    }

    fn tiny_png_base64() -> String {
        // Minimal 1x1 PNG header + payload sufficient for image header sniffing.
        let bytes: &[u8] = &[
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H',
            b'D', b'R',
        ];

        STANDARD.encode(bytes)
    }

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

        let overrides = ExternalScanRootsOverride {
            claude_dirs: Some(vec![claude_dir.clone()]),
            codex_dirs: Some(vec![codex_dir.clone()]),
            antigravity_dirs: Some(vec![ag_dir.clone()]),
        };

        let candidates = scan_external_chats_on_disk(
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
                assert_eq!(tool.tool_kind, ToolCallKind::Read);
                assert_eq!(tool.status, ToolCallStatus::Completed);
                assert_eq!(tool.output_text.as_deref(), Some("fn main() {}"));
            }
            other => panic!("expected tool call, got {other:?}"),
        }

        // Import Antigravity and verify Thought + ToolCall reconstruction.
        let (ag_rec, _) = import_external_chat(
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
        let del_kind = record.provider_kind;
        let del_ext_id = record.external_chat_id.clone();

        db.write(move |db| {
            db.delete_chat(
                &del_chat_id,
                &ChatDeleteOptions {
                    provider_kind: Some(del_kind),
                    external_chat_id: Some(del_ext_id),
                    deleted_at_ms: Some(now_ms()),
                },
            )
        })
        .await
        .unwrap();

        let rescanned = scan_external_chats_on_disk(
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

        let check_kind = p_claude.kind();
        let check_ext_id = deleted_cand.external_chat_id.clone();

        assert!(
            !db.read(move |db| db.is_chat_deleted(check_kind, &check_ext_id))
                .await
                .unwrap()
        );
    }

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

        let overrides = ExternalScanRootsOverride {
            claude_dirs: Some(vec![claude_dir.clone()]),
            codex_dirs: Some(Vec::new()),
            antigravity_dirs: Some(Vec::new()),
        };

        let candidates = scan_external_chats_on_disk(
            &db,
            &workspace,
            slice::from_ref(&provider),
            Some(&overrides),
            DEFAULT_MAX_FILES_PER_SOURCE,
        )
        .await;

        let (first, out1) = import_external_chat(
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
                &ChatRecordPatch {
                    lifecycle: Some(ChatLifecycle::Archived),
                    archived_at_ms: Some(Some(now_ms())),
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();

        let (second, out2) = import_external_chat(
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
                &ChatRecordPatch {
                    lifecycle: Some(ChatLifecycle::Open),
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();

        let (third, out3) = import_external_chat(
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

        let db = Database::open_in_memory().unwrap();
        let workspace = sample_workspace(&ws_dir);
        let provider = claude_provider("p-claude", &claude_dir);

        let overrides = ExternalScanRootsOverride {
            claude_dirs: Some(vec![claude_dir.clone()]),
            codex_dirs: Some(Vec::new()),
            antigravity_dirs: Some(Vec::new()),
        };

        let candidates = scan_external_chats_on_disk(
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

        let summary_db = Connection::open(desktop_root.join("conversation_summaries.db")).unwrap();

        summary_db
            .execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT NOT NULL DEFAULT '',
                    preview TEXT NOT NULL DEFAULT '',
                    step_count INTEGER NOT NULL DEFAULT 0,
                    last_modified_time TEXT NOT NULL,
                    workspace_uris TEXT NOT NULL,
                    parent_conversation_id TEXT NOT NULL DEFAULT '',
                    nesting_depth INTEGER NOT NULL DEFAULT 0
                );",
            )
            .unwrap();

        let uris_json = json!([ws_uri]).to_string();

        summary_db
            .execute(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    "desk-jsonl-1",
                    "Desktop JSONL Session",
                    "Preview text",
                    12_i64,
                    "2026-04-12 10:00:00+00:00",
                    uris_json,
                    "",
                    0_i64
                ],
            )
            .unwrap();

        summary_db
            .execute(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    "desk-sub-1",
                    "Subagent",
                    "Internal helper",
                    4_i64,
                    "2026-04-12 10:01:00+00:00",
                    uris_json,
                    "desk-jsonl-1",
                    1_i64
                ],
            )
            .unwrap();

        summary_db
            .execute(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    "desk-pb-1",
                    "Legacy Desktop PB Session",
                    "Fix graphics memory tree",
                    86_i64,
                    "2026-04-11 08:30:00.500+00:00",
                    uris_json,
                    "",
                    0_i64
                ],
            )
            .unwrap();

        // Ghost DB row with no .pb/.db file on disk must be skipped.
        summary_db
            .execute(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    "desk-ghost-1",
                    "Deleted Desktop Session",
                    "Gone",
                    10_i64,
                    "2026-04-10 08:30:00+00:00",
                    uris_json,
                    "",
                    0_i64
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

    #[tokio::test]
    async fn refresh_if_changed_and_local_activity_sync_status_preserve_watermarks() {
        let dir = TempDir::new().expect("tempdir");
        let ws_dir = dir.path().join("repo");
        let ag_root = dir.path().join("antigravity");

        let logs_dir = ag_root
            .join("brain")
            .join("ag-sync-1")
            .join(".system_generated")
            .join("logs");

        fs::create_dir_all(&ws_dir).unwrap();
        fs::create_dir_all(&logs_dir).unwrap();

        let ag_file = logs_dir.join("transcript_full.jsonl");

        let initial_line = json!({
            "step_index": 0,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "created_at": "2026-04-12T10:00:00Z",
            "content": "<USER_REQUEST>\nInitial task\n</USER_REQUEST>"
        })
        .to_string();

        fs::write(&ag_file, format!("{initial_line}\n")).unwrap();

        let db = Database::open_in_memory().unwrap();
        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).unwrap());
        let workspace = sample_workspace(&ws_dir);
        let provider = antigravity_provider("p-ag");

        let ws_seed = workspace.clone();
        let prov_seed = provider.clone();

        db.write(move |db| {
            db.upsert_workspace(&ws_seed, None)?;
            db.upsert_provider(&prov_seed, now_ms())
        })
        .await
        .unwrap();

        let overrides = ExternalScanRootsOverride {
            claude_dirs: Some(Vec::new()),
            codex_dirs: Some(Vec::new()),
            antigravity_dirs: Some(vec![ag_root]),
        };

        let candidates = scan_external_chats_on_disk(
            &db,
            &workspace,
            slice::from_ref(&provider),
            Some(&overrides),
            DEFAULT_MAX_FILES_PER_SOURCE,
        )
        .await;

        let ag_cand = candidates.into_iter().next().expect("ag candidate");

        let (record, _) = import_external_chat(&db, blobs, workspace, provider, ag_cand)
            .await
            .unwrap();

        assert!(
            !refresh_chat_sync_watermark_if_changed(&db, &record.chat_id, false)
                .await
                .unwrap(),
            "unchanged disk file must not report a watermark change"
        );

        let padding = "x".repeat(2048);

        let appended = format!(
            "{initial_line}\n{{\"step_index\":1,\"source\":\"SYSTEM\",\"type\":\"SYSTEM_MESSAGE\",\"content\":\"{padding}\"}}\n"
        );

        fs::write(&ag_file, appended).unwrap();

        let suppressed = build_local_activity_sync_status(&record);

        assert_eq!(suppressed.status, ExternalChatSyncState::UpToDate);
        assert_eq!(suppressed.size_delta_bytes, Some(0));

        assert!(
            refresh_chat_sync_watermark_if_changed(&db, &record.chat_id, false)
                .await
                .unwrap(),
            "grown disk file must advance watermark and return true"
        );

        let rec_id = record.chat_id.clone();

        let updated = db
            .read(move |db| db.get_chat(&rec_id))
            .await
            .unwrap()
            .unwrap();

        let check_after_window = now_ms().saturating_add(LOCAL_WRITE_SUPPRESSION_MS + 10_000);
        let synced_status = inspect_chat_external_sync(&updated, check_after_window);

        assert_eq!(synced_status.status, ExternalChatSyncState::UpToDate);
        assert_eq!(synced_status.size_delta_bytes, Some(0));
        assert!(
            !refresh_chat_sync_watermark_if_changed(&db, &record.chat_id, false)
                .await
                .unwrap(),
            "subsequent check without new disk write must return false"
        );
    }
}
