use std::collections::HashSet;

use nmd_base::id::{
    BackgroundTaskId, BlobId, BotAutomationId, BotAutomationRunId, BotId, ChatId, DeviceId,
    ProviderId, SubagentId, TerminalId, TerminalProfileId, ToolCallId, WorkspaceId,
};
use nmd_protocol::bot::{
    BotAutomationPrecheck, BotAutomationPrecheckResult, BotAutomationRunStatus,
    BotAutomationSchedule, BotAutomationTargetMode, BotAutomationTriggerType, BotItemStatus,
    BotRecordPatch, BotScriptMode,
};
use nmd_protocol::chat::{
    BackgroundTask, BackgroundTaskResourceLink, BackgroundTaskStatus, BackgroundTaskType,
    ChatBackendMeta, ExternalImportMeta, StoredComposerDraft, SubagentStatus,
};
use nmd_protocol::chat_recap::{ChatRecapQuery, RecapGranularity};
use nmd_protocol::fixtures::{assistant_msg_at, user_msg, user_msg_at};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::remote::{RemoteDevicePlatform, RemotePushEnvironment, RemotePushType};
use nmd_protocol::trust::WorkspaceTrustPolicy;
use nmd_protocol::workspace::{ChatLifecycle, ExternalChatSource, WorkspaceType};
use nmd_storage::Database;
use nmd_storage::mcp::McpServerScope;
use nmd_storage::provider::{PromptCacheTtl, ProviderApiConfig};
use nmd_storage::records::{
    ChatDeleteOptions, ChatListFilter, GlobalSearchQuery, GlobalSearchScope,
    RemoteDeviceHandshakeUpdate, RepoScriptTrustRecord, StoredRemotePairedDevice,
    TerminalPlacement, TerminalRecord,
};
use nmd_storage::secret_cipher::SecretCipher;
use rusqlite::Connection;
use tempfile::tempdir;

use super::sqlite_fixtures::{
    make_assistant_item, make_background_task, make_blob_ref, make_chat, make_claude_provider,
    make_stdio_mcp, make_user_item, make_workspace, run_migration_roundtrip,
};

#[test]
fn upgrades_v2_database_to_v3_with_terminals_table() {
    run_migration_roundtrip(
        "upgrade-v2-v3.db",
        |_| Ok(()),
        "DROP TABLE terminals; PRAGMA user_version = 2;",
        |db| {
            assert!(db.read().list_terminals()?.is_empty());
            Ok(())
        },
    );
}

#[test]
fn orthogonal_chat_titles_and_v3_to_v4_migration() {
    run_migration_roundtrip(
        "chat-titles-v4.db",
        |db| {
            db.upsert_workspace(&make_workspace("ws-title", "/repo", None), None)?;

            for (cid, title) in [
                ("chat-untitled", "New Chat"),
                ("chat-named", "Existing Auto Title"),
            ] {
                let mut chat = make_chat(cid, "ws-title", None);
                chat.title = title.to_string();
                db.upsert_chat(&chat)?;
            }

            Ok(())
        },
        "ALTER TABLE chats DROP COLUMN custom_title; PRAGMA user_version = 3;",
        |db| {
            let untitled_id = ChatId::from("chat-untitled");

            {
                let rx = db.read();
                let migrated_untitled = rx.get_chat(&untitled_id)?.expect("untitled chat");
                assert_eq!(migrated_untitled.title, "");
                assert_eq!(migrated_untitled.custom_title, None);
                assert_eq!(migrated_untitled.effective_title(), "");

                let migrated_named = rx
                    .get_chat(&ChatId::from("chat-named"))?
                    .expect("named chat");
                assert_eq!(migrated_named.title, "Existing Auto Title");
                assert_eq!(migrated_named.custom_title, None);
                assert_eq!(migrated_named.effective_title(), "Existing Auto Title");
            }

            // Auto title sets title without creating a custom_title override.
            let auto_1 = db
                .update_chat_auto_title(&untitled_id, "First Harness Title", 1000)?
                .expect("updated chat");
            assert_eq!(auto_1.title, "First Harness Title");
            assert_eq!(auto_1.custom_title, None);
            assert_eq!(auto_1.effective_title(), "First Harness Title");

            // User rename writes custom_title while preserving the harness title column.
            let pinned = db
                .rename_chat(&untitled_id, Some("Pinned Tab"), 2000)?
                .expect("renamed chat");
            assert_eq!(pinned.title, "First Harness Title");
            assert_eq!(pinned.custom_title.as_deref(), Some("Pinned Tab"));
            assert_eq!(pinned.effective_title(), "Pinned Tab");

            // Later auto title updates title without overwriting custom_title or regressing updated_at_ms.
            let auto_2 = db
                .update_chat_auto_title(&untitled_id, "Later Harness Title", 1500)?
                .expect("auto updated while locked");
            assert_eq!(auto_2.title, "Later Harness Title");
            assert_eq!(auto_2.custom_title.as_deref(), Some("Pinned Tab"));
            assert_eq!(auto_2.effective_title(), "Pinned Tab");
            assert_eq!(auto_2.updated_at_ms, 2000);

            // Clearing custom_title restores the latest harness auto title immediately.
            let unlocked = db
                .rename_chat(&untitled_id, None, 4000)?
                .expect("unlocked chat");
            assert_eq!(unlocked.title, "Later Harness Title");
            assert_eq!(unlocked.custom_title, None);
            assert_eq!(unlocked.effective_title(), "Later Harness Title");

            Ok(())
        },
    );
}

#[test]
fn upgrades_v1_through_v8_preserving_subagent_children_and_fk_integrity() {
    let (_dir, db_path) = run_migration_roundtrip(
        "upgrade-v1-v8.db",
        |db| {
            db.upsert_workspace(&make_workspace("ws-v1", "/repo/v1", None), None)?;
            db.upsert_chat(&make_chat("chat-v1", "ws-v1", None))?;

            db.upsert_remote_paired_device(&StoredRemotePairedDevice::test(
                "dev-v1",
                "pub-v1",
                "iPad",
                RemoteDevicePlatform::Ipados,
            ))?;

            Ok(())
        },
        // Downgrade to v1 with a subagent + child transcript row so v1->v2 and v5->v6 rebuilds run with FK checks.
        "PRAGMA foreign_keys = OFF;
         DROP TABLE transcript_search_fts;
         DROP TABLE transcript_search_docs;
         DROP TABLE terminals;
         DROP TABLE chat_subagents;
         CREATE TABLE chat_subagents (
           chat_id TEXT NOT NULL REFERENCES chats(chat_id) ON DELETE CASCADE,
           subagent_id TEXT NOT NULL, group_id TEXT NOT NULL DEFAULT '',
           parent_subagent_id TEXT, turn INTEGER NOT NULL DEFAULT 0, label TEXT NOT NULL,
           agent_type TEXT, model TEXT, effort TEXT, status TEXT NOT NULL, tokens INTEGER,
           started_at_ms INTEGER NOT NULL, settled_at_ms INTEGER, last_message TEXT,
           can_stop INTEGER NOT NULL DEFAULT 0, has_transcript INTEGER NOT NULL DEFAULT 1,
           updated_at_ms INTEGER NOT NULL, PRIMARY KEY (chat_id, subagent_id)
         );
         INSERT INTO chat_subagents (
           chat_id, subagent_id, group_id, turn, label, status, started_at_ms, updated_at_ms
         ) VALUES ('chat-v1', 'sub-v1', 'grp-1', 1, 'Legacy Worker', 'completed', 100, 100);
         INSERT INTO subagent_transcript_items (
           chat_id, subagent_id, seq, item_id, turn, kind, payload_json, created_at_ms
         ) VALUES ('chat-v1', 'sub-v1', 0, 'sub-item-1', 1, 'user_message', '{}', 100);
         PRAGMA user_version = 1;
         PRAGMA foreign_keys = ON;",
        |db| {
            let rx = db.read();
            let subagents = rx.list_chat_subagents(&ChatId::from("chat-v1"))?;
            let devices = rx.list_remote_paired_devices()?;
            assert_eq!(subagents.len(), 1);
            assert_eq!(subagents[0].summary.label, "Legacy Worker");
            assert_eq!(devices.len(), 1);
            assert_eq!(devices[0].name, "iPad");

            Ok(())
        },
    );

    let raw = Connection::open(&db_path).unwrap();

    let idx_count: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_remote_devices_last_seen'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(idx_count, 1);
}

#[test]
fn count_deleted_tombstones_contiguous_check_and_incremental_transcript_delta() {
    let _ = Database::open_in_memory_and_hydrate(|db| {
        assert_eq!(db.read().count_deleted_tombstones()?, 0);
        db.upsert_workspace(&make_workspace("ws-delta", "/repo/delta", None), None)?;
        let chat = make_chat("chat-delta", "ws-delta", None);
        db.upsert_chat(&chat)?;

        // Tombstone count matches storage stats across inserts and clears.
        let tombstone_chat = make_chat("chat-tomb", "ws-delta", None);
        db.upsert_chat(&tombstone_chat)?;
        db.delete_chat(&tombstone_chat.chat_id, &ChatDeleteOptions::default())?;

        {
            let rx = db.read();
            assert_eq!(rx.count_deleted_tombstones()?, 1);
            assert_eq!(
                rx.count_deleted_tombstones()?,
                rx.get_storage_stats()?.deleted_tombstone_count
            );

            // Empty chat matches contiguous len 0, not 1.
            assert!(rx.transcript_matches_contiguous_len(&chat.chat_id, 0)?);
            assert!(!rx.transcript_matches_contiguous_len(&chat.chat_id, 1)?);
        }

        let blob_0 = BlobId::from("1".repeat(64));
        let blob_1 = BlobId::from("2".repeat(64));
        let blob_2 = BlobId::from("3".repeat(64));

        // Incremental append into an empty chat.
        db.apply_transcript_delta(
            &chat.chat_id,
            None,
            &[
                (
                    0,
                    make_user_item(
                        "u0",
                        1,
                        "first",
                        vec![make_blob_ref(&blob_0, "image/png", 10)],
                        10,
                    ),
                ),
                (
                    1,
                    make_assistant_item(
                        "a1",
                        1,
                        "initial reply",
                        Some(vec![make_blob_ref(&blob_1, "image/png", 12)]),
                        true,
                        20,
                    ),
                ),
            ],
        )?;

        {
            let rx = db.read();
            assert!(rx.transcript_matches_contiguous_len(&chat.chat_id, 2)?);
            assert!(!rx.transcript_matches_contiguous_len(&chat.chat_id, 3)?);
            assert_eq!(
                rx.list_referenced_blob_ids()?,
                HashSet::from([blob_0.clone(), blob_1])
            );
        }

        // Update seq 1 in place (replacing its image ref with blob_2) and append seq 2.
        db.apply_transcript_delta(
            &chat.chat_id,
            None,
            &[
                (
                    1,
                    make_assistant_item(
                        "a1",
                        1,
                        "updated reply",
                        Some(vec![make_blob_ref(&blob_2, "image/png", 14)]),
                        false,
                        20,
                    ),
                ),
                (2, user_msg_at("u2", 2, "second", 30)),
            ],
        )?;

        {
            let rx = db.read();
            assert!(rx.transcript_matches_contiguous_len(&chat.chat_id, 3)?);
            assert_eq!(
                rx.list_referenced_blob_ids()?,
                HashSet::from([blob_0.clone(), blob_2])
            );
        }

        // Combined truncate_from_seq=1 + upsert at seq=1 drops old seq 1 & 2 atomically.
        db.apply_transcript_delta(
            &chat.chat_id,
            Some(1),
            &[(1, user_msg_at("u1-rewound", 2, "rewound prompt", 40))],
        )?;

        {
            let rx = db.read();
            let tail = rx.get_transcript_tail(&chat.chat_id, 10)?;
            assert_eq!(tail.total_items, 2);
            assert_eq!(tail.items[0].id().as_str(), "u0");
            assert_eq!(tail.items[1].id().as_str(), "u1-rewound");
            assert_eq!(rx.list_referenced_blob_ids()?, HashSet::from([blob_0]));
        }

        // Gap in seq numbers must fail the contiguous length check.
        db.upsert_transcript_item(&chat.chat_id, 5, &user_msg_at("u5", 3, "sparse", 50))?;
        assert!(
            !db.read()
                .transcript_matches_contiguous_len(&chat.chat_id, 3)?
        );

        Ok(())
    })
    .unwrap();
}

#[test]
fn temporary_workspaces_activate_and_purge_cascade() {
    let _ = Database::open_in_memory_and_hydrate(|db| {
        for (id, path, temporary) in [
            ("ws-perm", "/repo/perm", false),
            ("ws-temp-keep", "/repo/temp-keep", true),
            ("ws-temp-drop", "/repo/temp-drop", true),
        ] {
            let mut ws = make_workspace(id, path, None);
            ws.temporary = temporary;
            db.upsert_workspace(&ws, None)?;
        }

        for (cid, ws) in [
            ("chat-perm", "ws-perm"),
            ("chat-keep", "ws-temp-keep"),
            ("chat-drop", "ws-temp-drop"),
        ] {
            db.upsert_chat(&make_chat(cid, ws, None))?;
        }

        db.upsert_terminal(&TerminalRecord::test(
            "term-drop",
            "ws-temp-drop",
            TerminalPlacement::WorkspaceTab,
            "/repo/temp-drop",
            "pwsh",
            "Temp Shell",
        ))?;

        // Promoting a temporary workspace persists it across temporary workspace purges.
        assert!(db.set_workspace_temporary(&WorkspaceId::from("ws-temp-keep"), false, 500)?);
        let purge = db.delete_temporary_workspaces()?;
        assert_eq!(purge.workspace_ids, vec![WorkspaceId::from("ws-temp-drop")]);
        assert_eq!(purge.chat_ids, vec![ChatId::from("chat-drop")]);
        assert_eq!(purge.terminal_ids, vec![TerminalId::from("term-drop")]);

        let rx = db.read();

        let remaining_ws: Vec<String> = rx
            .list_workspaces()?
            .into_iter()
            .map(|ws| ws.id.to_string())
            .collect();

        assert_eq!(remaining_ws, vec!["ws-perm", "ws-temp-keep"]);
        assert!(
            !rx.get_workspace(&WorkspaceId::from("ws-temp-keep"))?
                .unwrap()
                .temporary
        );
        assert!(rx.get_chat(&ChatId::from("chat-keep"))?.is_some());
        assert!(rx.get_chat(&ChatId::from("chat-drop"))?.is_none());
        assert!(rx.list_terminals()?.is_empty());

        Ok(())
    })
    .unwrap();
}

#[test]
fn pinned_workspaces_and_chats_persist_and_archive_clears_pin() {
    let _ = Database::open_in_memory_and_hydrate(|db| {
        for (idx, (id, path)) in [
            ("ws-a", "/repo/a"),
            ("ws-b", "/repo/b"),
            ("ws-c", "/repo/c"),
        ]
        .into_iter()
        .enumerate()
        {
            db.upsert_workspace(&make_workspace(id, path, None), Some(idx as i64))?;
        }

        assert!(db.set_workspace_pinned(&WorkspaceId::from("ws-c"), true, 300)?);

        let listed_ws: Vec<(String, bool)> = db
            .read()
            .list_workspaces()?
            .into_iter()
            .map(|ws| (ws.id.to_string(), ws.pinned))
            .collect();

        assert_eq!(
            listed_ws,
            vec![
                ("ws-c".to_string(), true),
                ("ws-a".to_string(), false),
                ("ws-b".to_string(), false),
            ]
        );

        for (order, cid) in ["chat-1", "chat-2"].into_iter().enumerate() {
            let mut chat = make_chat(cid, "ws-a", None);
            chat.tab_order = order as i64;
            db.upsert_chat(&chat)?;
        }

        let chat_2_id = ChatId::from("chat-2");

        assert!(
            db.set_chat_pinned(&chat_2_id, true, 400)?
                .expect("pinned")
                .pinned
        );

        let listed_chats: Vec<(String, bool)> = db
            .read()
            .list_chats(&ChatListFilter {
                workspace_id: Some(WorkspaceId::from("ws-a")),
                ..ChatListFilter::default()
            })?
            .into_iter()
            .map(|chat| (chat.chat_id.to_string(), chat.pinned))
            .collect();

        assert_eq!(
            listed_chats,
            vec![("chat-2".to_string(), true), ("chat-1".to_string(), false)]
        );

        // Archiving a pinned chat clears its pinned state.
        let archived = db.archive_chat(&chat_2_id, 500)?.expect("archived chat");
        assert_eq!(archived.lifecycle, ChatLifecycle::Archived);
        assert!(!archived.pinned);

        Ok(())
    })
    .unwrap();
}

#[test]
fn migrates_v9_to_v10_and_backfills_chat_last_activity_at_ms() {
    run_migration_roundtrip(
        "migrate-v9-to-v10.sqlite3",
        |db| {
            db.upsert_workspace(&make_workspace("ws-v10", "/repo-v10", None), None)?;

            let mut empty_chat = make_chat("chat-empty", "ws-v10", None);
            empty_chat.updated_at_ms = 5_000;
            empty_chat.last_activity_at_ms = None;
            db.upsert_chat(&empty_chat)?;

            let mut active_chat = make_chat("chat-active", "ws-v10", None);
            active_chat.updated_at_ms = 9_000;
            active_chat.last_activity_at_ms = None;
            db.upsert_chat(&active_chat)?;

            db.append_transcript_items(
                &active_chat.chat_id,
                0,
                &[user_msg_at("u-v10-1", 1, "Persisted message", 7_500)],
            )?;

            let mut external_chat = make_chat("chat-external", "ws-v10", None);
            external_chat.updated_at_ms = 8_200;
            external_chat.last_activity_at_ms = None;

            external_chat.backend_meta = ChatBackendMeta {
                external_import: Some(ExternalImportMeta {
                    source: ExternalChatSource::Claude,
                    imported_at_ms: 8_200,
                    source_cwd: None,
                    file_path: None,
                    synced_mtime_ms: None,
                    synced_size_bytes: None,
                    dismissed_mtime_ms: None,
                    dismissed_size_bytes: None,
                    last_local_write_at_ms: None,
                }),
                ..ChatBackendMeta::default()
            };

            db.upsert_chat(&external_chat)?;

            Ok(())
        },
        "ALTER TABLE chats DROP COLUMN last_activity_at_ms; PRAGMA user_version = 9;",
        |db| {
            let rx = db.read();

            assert_eq!(
                rx.get_chat(&ChatId::from("chat-empty"))?
                    .unwrap()
                    .last_activity_at_ms,
                None
            );
            assert_eq!(
                rx.get_chat(&ChatId::from("chat-active"))?
                    .unwrap()
                    .last_activity_at_ms,
                Some(7_500)
            );
            assert_eq!(
                rx.get_chat(&ChatId::from("chat-external"))?
                    .unwrap()
                    .last_activity_at_ms,
                Some(8_200)
            );

            Ok(())
        },
    );
}

#[test]
fn get_recent_user_prompts_dedups_consecutive_and_respects_limit() {
    let _ = Database::open_in_memory_and_hydrate(|db| {
        db.upsert_provider(&make_claude_provider("claude"), 1_000)?;
        db.upsert_workspace(&make_workspace("ws-1", "/repo", Some("claude")), None)?;
        db.upsert_chat(&make_chat("chat-1", "ws-1", Some("claude")))?;
        db.upsert_chat(&make_chat("chat-2", "ws-1", Some("claude")))?;

        db.append_transcript_items(
            &ChatId::from("chat-1"),
            0,
            &[
                user_msg("u1", 1, "first prompt"),
                assistant_msg_at("a1", 1, "reply 1", false, 1001),
                user_msg("u2", 2, "  second\nline two  "),
                user_msg("u3", 3, "   "),
                user_msg("u4", 4, "second\nline two"),
                user_msg("u5", 5, "first prompt"),
                user_msg("u6", 6, "latest prompt"),
                user_msg("u7", 7, "latest prompt"),
            ],
        )?;

        db.append_transcript_items(
            &ChatId::from("chat-2"),
            0,
            &[user_msg("o1", 1, "other chat")],
        )?;

        let c1 = ChatId::from("chat-1");
        let rx = db.read();

        assert_eq!(
            rx.get_recent_user_prompts(&c1, 20)?,
            vec![
                "first prompt",
                "second\nline two",
                "first prompt",
                "latest prompt",
            ]
        );
        assert_eq!(
            rx.get_recent_user_prompts(&c1, 2)?,
            vec!["first prompt", "latest prompt"]
        );
        assert!(rx.get_recent_user_prompts(&c1, 0)?.is_empty());

        Ok(())
    })
    .unwrap();
}

#[test]
fn v11_to_v12_migration_adds_workspaces_removed_at_ms() {
    run_migration_roundtrip(
        "migrate-v11-v12.sqlite",
        |db| db.upsert_workspace(&make_workspace("ws-v11", "/tmp/ws-v11", None), Some(0)),
        "ALTER TABLE workspaces DROP COLUMN removed_at_ms; PRAGMA user_version = 11;",
        |db| {
            let rx = db.read();
            let workspaces = rx.list_workspaces()?;
            assert_eq!(workspaces.len(), 1);
            assert_eq!(workspaces[0].id, WorkspaceId::from("ws-v11"));
            assert!(rx.list_removed_workspaces()?.is_empty());
            Ok(())
        },
    );
}

#[test]
fn remove_workspace_keep_data_hides_and_restores_all_child_records() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("keep-data-workspace.sqlite");
    let cipher = SecretCipher::new(&[0x5Au8; 32]);

    let _ = Database::open_and_hydrate(&db_path, |db| {
        let mut ws = make_workspace("ws-keep", "/tmp/keep-data-repo", Some("prov-1"));
        ws.name = "Keep Data Repo".to_string();
        db.upsert_provider(&make_claude_provider("prov-1"), 1_000)?;
        db.upsert_workspace(&ws, Some(0))?;
        let mut chat = make_chat("chat-keep", "ws-keep", Some("prov-1"));
        chat.title = "Preserved Conversation".to_string();
        db.upsert_chat(&chat)?;
        let blob_id = BlobId::from("a".repeat(64));

        db.append_transcript_items(
            &chat.chat_id,
            0,
            &[make_user_item(
                "u-keep",
                1,
                "unique_preserved_needle in workspace transcript",
                vec![make_blob_ref(&blob_id, "image/png", 128)],
                1_000,
            )],
        )?;

        db.set_draft(
            &chat.chat_id,
            &StoredComposerDraft {
                text: "unsent draft text".to_string(),
                ..StoredComposerDraft::default()
            },
            1_100,
        )?;

        let term = TerminalRecord {
            profile_id: Some(TerminalProfileId::from("default")),
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
            ..TerminalRecord::test(
                "term-keep",
                ws.id.as_str(),
                TerminalPlacement::WorkspaceTab,
                &ws.root_path,
                "pwsh",
                "Shell",
            )
        };
        db.upsert_terminal(&term)?;

        db.upsert_mcp_server(
            &make_stdio_mcp(
                "mcp-global",
                "global-mcp",
                McpServerScope::Global,
                None,
                "npx",
            ),
            &cipher,
        )?;

        db.upsert_mcp_server(
            &make_stdio_mcp(
                "mcp-ws",
                "workspace-mcp",
                McpServerScope::Workspace,
                Some(ws.id.clone()),
                "node",
            ),
            &cipher,
        )?;

        db.upsert_repo_script_trust(&RepoScriptTrustRecord {
            workspace_id: ws.id.clone(),
            target_key: "workspace-pretrust-scripts".to_string(),
            latest_hash: Some("hash-1".to_string()),
            previous_hashes: vec![],
            always_trust: true,
            approved_files: vec![],
            approved_at_ms: 1_000,
            updated_at_ms: 1_000,
        })?;

        let needle_query = GlobalSearchQuery {
            raw_query: "unique_preserved_needle".to_string(),
            scope: GlobalSearchScope::All,
            ..GlobalSearchQuery::default()
        };

        // 1. Soft-remove keeping database data.
        assert!(db.remove_workspace_keep_data(&ws.id, 9_000)?);
        assert!(!db.remove_workspace_keep_data(&ws.id, 9_500)?);

        // Active views and global search hide the removed workspace and its child records.
        {
            let rx = db.read();
            assert!(rx.list_workspaces()?.is_empty());
            assert_eq!(rx.list_removed_workspaces()?.len(), 1);
            assert!(rx.list_chats(&ChatListFilter::default())?.is_empty());
            assert!(rx.list_terminals()?.is_empty());
            assert!(rx.list_drafts()?.is_empty());
            assert!(rx.list_repo_script_trusts(None)?.is_empty());
            let active_mcp = rx.list_mcp_servers(&cipher)?;
            assert_eq!(active_mcp.len(), 1);
            assert_eq!(active_mcp[0].id.as_str(), "mcp-global");

            let stats = rx.get_storage_stats()?;
            assert_eq!(stats.workspace_count, 0);
            assert_eq!(stats.transcript_item_count, 1);
            assert!(rx.list_referenced_blob_ids()?.contains(&blob_id));

            let hidden_search = rx.global_search(&needle_query)?;
            assert!(hidden_search.workspaces.is_empty());
            assert!(hidden_search.conversations.is_empty());

            // Targeted workspace reads still see every preserved record.
            assert_eq!(
                rx.list_chats(&ChatListFilter {
                    workspace_id: Some(ws.id.clone()),
                    include_archived: true,
                    ..ChatListFilter::default()
                })?
                .len(),
                1
            );
            assert_eq!(rx.list_workspace_terminals(&ws.id)?.len(), 1);
            assert_eq!(rx.list_workspace_drafts(&ws.id)?.len(), 1);
            assert_eq!(rx.list_workspace_mcp_servers(&ws.id, &cipher)?.len(), 1);
            assert_eq!(rx.list_workspace_repo_script_trusts(&ws.id, None)?.len(), 1);
        }

        // 2. Restore the workspace and verify all child data & search immediately reappear.
        let mut restored_ws = ws.clone();
        restored_ws.name = "Restored Repo".to_string();
        restored_ws.updated_at_ms = 10_000;
        assert!(db.restore_workspace(&restored_ws)?);

        {
            let rx = db.read();
            let active_workspaces = rx.list_workspaces()?;
            assert_eq!(active_workspaces.len(), 1);
            assert_eq!(active_workspaces[0].id, ws.id);
            assert_eq!(active_workspaces[0].name, "Restored Repo");
            assert!(rx.list_removed_workspaces()?.is_empty());
            assert_eq!(rx.list_chats(&ChatListFilter::default())?.len(), 1);
            assert_eq!(rx.list_terminals()?.len(), 1);
            assert_eq!(rx.list_drafts()?.len(), 1);
            assert_eq!(rx.list_mcp_servers(&cipher)?.len(), 2);
            assert_eq!(rx.list_repo_script_trusts(None)?.len(), 1);

            let restored_search = rx.global_search(&needle_query)?;
            assert_eq!(restored_search.conversations.len(), 1);
            assert_eq!(restored_search.conversations[0].chat_id, chat.chat_id);
        }

        // 3. Hard delete purges everything permanently.
        let deleted_chats = db.delete_workspace(&ws.id)?;
        assert_eq!(deleted_chats, vec![chat.chat_id]);
        let rx = db.read();
        assert!(rx.list_workspaces()?.is_empty());
        assert!(rx.list_removed_workspaces()?.is_empty());
        assert!(rx.list_referenced_blob_ids()?.is_empty());

        Ok(())
    })
    .unwrap();
}

#[test]
fn v14_to_v15_migration_preserves_background_tasks_and_remote_host_config() {
    run_migration_roundtrip(
        "migrate-v14-v15.sqlite",
        |db| {
            db.upsert_workspace(&make_workspace("ws-v14", "/repo/v14", None), None)?;
            db.upsert_chat(&make_chat("chat-v14", "ws-v14", None))?;
            Ok(())
        },
        "PRAGMA foreign_keys = OFF;
         DROP TABLE chat_background_tasks;
         CREATE TABLE chat_background_tasks (
           chat_id TEXT NOT NULL REFERENCES chats(chat_id) ON DELETE CASCADE,
           task_id TEXT NOT NULL, group_id TEXT NOT NULL, turn INTEGER NOT NULL DEFAULT 0,
           task_kind TEXT NOT NULL, label TEXT NOT NULL, command TEXT, cwd TEXT,
           status TEXT NOT NULL, exit_code INTEGER, progress TEXT, summary TEXT, error TEXT,
           output_preview TEXT, output_file TEXT, resource_links_json TEXT,
           parent_tool_call_id TEXT, parent_subagent_id TEXT, started_at_ms INTEGER NOT NULL,
           settled_at_ms INTEGER, duration_ms INTEGER, can_stop INTEGER NOT NULL DEFAULT 0,
           has_output INTEGER NOT NULL DEFAULT 0, updated_at_ms INTEGER NOT NULL,
           PRIMARY KEY (chat_id, task_id)
         );
         INSERT INTO chat_background_tasks (
           chat_id, task_id, group_id, turn, task_kind, label, command, cwd, status, exit_code,
           progress, summary, error, output_preview, output_file, resource_links_json,
           parent_tool_call_id, parent_subagent_id, started_at_ms, settled_at_ms, duration_ms,
           can_stop, has_output, updated_at_ms
         ) VALUES (
           'chat-v14', 'bg-legacy', 'grp-1', 2, 'command', 'Build', 'cargo build', '/repo/v14',
           'completed', 0, '100%', 'done', NULL, 'ok', '/tmp/out.log',
           '[{\"name\":\"Log\",\"uri\":\"file:///tmp/out.log\"}]', 'tc-1', 'sub-1',
           1000, 2000, 1000, 0, 1, 2000
         );
         DROP TABLE remote_host_config;
         CREATE TABLE remote_host_config (
           id INTEGER PRIMARY KEY CHECK (id = 1), enabled INTEGER NOT NULL DEFAULT 0,
           device_name TEXT NOT NULL, lan_enabled INTEGER NOT NULL DEFAULT 1,
           lan_port INTEGER NOT NULL DEFAULT 47470, lan_announce INTEGER NOT NULL DEFAULT 1,
           lan_wss_urls_json TEXT NOT NULL DEFAULT '[]', web_app_url TEXT, relay_url TEXT,
           relay_fallback_url TEXT, relay_access_key_enc BLOB, relay_host_token_enc BLOB,
           device_private_key_enc BLOB NOT NULL, device_public_key_b64 TEXT NOT NULL,
           wt_cert_current_der BLOB, wt_cert_current_key_enc BLOB,
           wt_cert_current_expires_ms INTEGER, wt_cert_next_der BLOB,
           wt_cert_next_key_enc BLOB, wt_cert_next_expires_ms INTEGER,
           updated_at_ms INTEGER NOT NULL
         );
         INSERT INTO remote_host_config (
           id, enabled, device_name, lan_enabled, lan_port, lan_announce,
           lan_wss_urls_json, web_app_url, relay_url, relay_fallback_url,
           relay_access_key_enc, relay_host_token_enc, device_private_key_enc,
           device_public_key_b64, wt_cert_current_der, wt_cert_current_key_enc,
           wt_cert_current_expires_ms, wt_cert_next_der, wt_cert_next_key_enc,
           wt_cert_next_expires_ms, updated_at_ms
         ) VALUES (
           1, 1, 'Legacy Mac', 1, 47480, 0,
           '[\"wss://host.ts.net/v3\"]', 'https://nmd.f32.io',
           'https://relay-a.example', 'https://relay-b.example',
           X'010203', X'0405', X'AABBCC', 'pub-v14',
           X'3082', X'DDEE', 999999, X'3083', X'FF00', 1111111, 5000
         );
         PRAGMA user_version = 14;
         PRAGMA foreign_keys = ON;",
        |db| {
            let chat_id = ChatId::from("chat-v14");
            let tasks = db.read().list_chat_background_tasks(&chat_id)?;
            assert_eq!(tasks.len(), 1);

            let task = &tasks[0].summary;

            assert_eq!(task.task_id, BackgroundTaskId::from("bg-legacy"));
            assert_eq!(task.group_id, "grp-1");
            assert_eq!(task.turn, 2);
            assert_eq!(task.task_type, BackgroundTaskType::Command);
            assert_eq!(task.command.as_deref(), Some("cargo build"));
            assert_eq!(task.status, BackgroundTaskStatus::Completed);
            assert_eq!(task.exit_code, Some(0));
            assert_eq!(task.parent_tool_call_id, Some(ToolCallId::from("tc-1")));
            assert_eq!(task.parent_subagent_id, Some(SubagentId::from("sub-1")));
            assert_eq!(
                task.resource_links,
                Some(vec![BackgroundTaskResourceLink {
                    name: "Log".to_string(),
                    uri: "file:///tmp/out.log".to_string(),
                    title: None,
                    description: None,
                }])
            );
            assert_eq!(task.has_output, Some(true));
            assert_eq!(task.can_stop, Some(false));

            // Verify v15 preserves is_daemon and merges omitted fields on conflict.
            let daemon = BackgroundTask {
                command: Some("pnpm dev".to_string()),
                cwd: Some("/repo/v14".to_string()),
                can_stop: Some(true),
                has_output: Some(true),
                is_daemon: Some(true),
                ..make_background_task(
                    "bg-daemon",
                    "grp-2",
                    3,
                    "Dev Server",
                    BackgroundTaskStatus::Running,
                    3000,
                )
            };
            db.upsert_chat_background_task(&chat_id, &daemon, Some(3000))?;

            let patch = BackgroundTask {
                command: None,
                cwd: None,
                is_daemon: None,
                status: BackgroundTaskStatus::Stopped,
                settled_at_ms: Some(4000),
                ..daemon
            };
            db.upsert_chat_background_task(&chat_id, &patch, Some(4000))?;

            let rx = db.read();
            let updated_tasks = rx.list_chat_background_tasks(&chat_id)?;
            assert_eq!(updated_tasks.len(), 2);
            let saved_daemon = &updated_tasks[1].summary;
            assert_eq!(saved_daemon.command.as_deref(), Some("pnpm dev"));
            assert_eq!(saved_daemon.is_daemon, Some(true));
            assert_eq!(saved_daemon.status, BackgroundTaskStatus::Stopped);

            let cfg = rx
                .get_remote_host_config()?
                .expect("migrated remote_host_config");

            assert!(cfg.enabled);
            assert_eq!(cfg.device_name, "Legacy Mac");
            assert_eq!(cfg.lan_port, 47480);
            assert!(!cfg.lan_announce);
            assert_eq!(cfg.lan_wss_urls, vec!["wss://host.ts.net/v3"]);
            assert_eq!(cfg.relay_url.as_deref(), Some("https://relay-a.example"));
            assert_eq!(
                cfg.relay_fallback_url.as_deref(),
                Some("https://relay-b.example")
            );
            assert_eq!(cfg.relay_access_key_enc, Some(vec![0x01, 0x02, 0x03]));
            assert_eq!(cfg.relay_host_token_enc, Some(vec![0x04, 0x05]));
            assert_eq!(cfg.device_private_key_enc, vec![0xAA, 0xBB, 0xCC]);
            assert_eq!(cfg.device_public_key_b64, "pub-v14");

            let cur = cfg.wt_cert_current.expect("current wt cert");
            assert_eq!(cur.cert_der, vec![0x30, 0x82]);
            assert_eq!(cur.key_der_enc, vec![0xDD, 0xEE]);
            assert_eq!(cur.expires_at_ms, 999_999);
            let next = cfg.wt_cert_next.expect("next wt cert");
            assert_eq!(next.cert_der, vec![0x30, 0x83]);
            assert_eq!(next.key_der_enc, vec![0xFF, 0x00]);
            assert_eq!(next.expires_at_ms, 1_111_111);
            assert_eq!(cfg.updated_at_ms, 5000);

            Ok(())
        },
    );
}

#[test]
fn v15_to_v16_migration_roundtrips_all_eight_tables_and_preserves_fks() {
    let (_dir, db_path) = run_migration_roundtrip(
        "migrate-v15-v16.sqlite",
        |_| Ok(()),
        r#"
        PRAGMA foreign_keys = OFF;
        DROP TABLE bot_automation_runs;
        DROP TABLE bot_automations;
        DROP TABLE bots;
        DROP TABLE remote_paired_devices;
        DROP TABLE chat_subagents;
        DROP TABLE terminals;
        DROP TABLE workspaces;
        DROP TABLE providers;

        CREATE TABLE providers (
          id TEXT PRIMARY KEY,
          kind TEXT NOT NULL CHECK (kind IN ('antigravity', 'claude', 'codex', 'dsh', 'acp')),
          name TEXT NOT NULL, icon TEXT NOT NULL DEFAULT '', accent_color TEXT,
          enabled INTEGER NOT NULL DEFAULT 1, is_builtin INTEGER NOT NULL DEFAULT 0,
          options_json TEXT NOT NULL DEFAULT '{}', env_json TEXT NOT NULL DEFAULT '[]',
          models_json TEXT, cache_ttl_json TEXT, sort_order INTEGER NOT NULL DEFAULT 0,
          updated_at_ms INTEGER NOT NULL
        );
        CREATE TABLE workspaces (
          id TEXT PRIMARY KEY, name TEXT NOT NULL, root_path TEXT NOT NULL,
          root_path_key TEXT NOT NULL UNIQUE, additional_dirs_json TEXT NOT NULL DEFAULT '[]',
          trust_policy TEXT, default_provider_id TEXT REFERENCES providers(id) ON DELETE SET NULL,
          workspace_type TEXT NOT NULL DEFAULT 'standard', bot_id TEXT,
          temporary INTEGER NOT NULL DEFAULT 0, pinned INTEGER NOT NULL DEFAULT 0,
          sort_order INTEGER NOT NULL DEFAULT 0, created_at_ms INTEGER NOT NULL,
          updated_at_ms INTEGER NOT NULL, removed_at_ms INTEGER
        );
        CREATE TABLE terminals (
          id TEXT PRIMARY KEY,
          workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
          chat_id TEXT REFERENCES chats(chat_id) ON DELETE CASCADE,
          profile_id TEXT, cwd TEXT NOT NULL, shell TEXT NOT NULL,
          title TEXT NOT NULL DEFAULT '', custom_title TEXT,
          hibernated INTEGER NOT NULL DEFAULT 0, drawer_open INTEGER NOT NULL DEFAULT 0,
          created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL
        );
        CREATE TABLE chat_subagents (
          chat_id TEXT NOT NULL REFERENCES chats(chat_id) ON DELETE CASCADE,
          subagent_id TEXT NOT NULL, parent_subagent_id TEXT, turn INTEGER NOT NULL DEFAULT 0,
          label TEXT NOT NULL, agent_type TEXT, model TEXT, effort TEXT, status TEXT NOT NULL,
          tokens INTEGER, tool_count INTEGER, started_at_ms INTEGER NOT NULL,
          settled_at_ms INTEGER, last_message TEXT, error TEXT,
          is_background INTEGER NOT NULL DEFAULT 0, can_stop INTEGER NOT NULL DEFAULT 0,
          has_transcript INTEGER NOT NULL DEFAULT 1, updated_at_ms INTEGER NOT NULL,
          PRIMARY KEY (chat_id, subagent_id)
        );
        CREATE TABLE remote_paired_devices (
          device_id TEXT PRIMARY KEY, public_key_b64 TEXT NOT NULL UNIQUE, name TEXT NOT NULL,
          platform TEXT NOT NULL, app_version TEXT NOT NULL DEFAULT '',
          paired_at_ms INTEGER NOT NULL, last_seen_at_ms INTEGER NOT NULL,
          last_hello_ms INTEGER NOT NULL DEFAULT 0, push_endpoint TEXT, push_token TEXT,
          push_environment TEXT, push_key_enc BLOB, push_kinds_json TEXT NOT NULL DEFAULT '[]'
        );
        CREATE TABLE bots (
          id TEXT PRIMARY KEY, name TEXT NOT NULL, slug TEXT NOT NULL UNIQUE,
          workspace_id TEXT NOT NULL UNIQUE REFERENCES workspaces(id) ON DELETE CASCADE,
          provider_id TEXT NOT NULL REFERENCES providers(id) ON DELETE RESTRICT,
          model_override TEXT, thought_level_override TEXT, permission_mode TEXT,
          avatar_emoji TEXT, avatar_color TEXT,
          home_chat_id TEXT REFERENCES chats(chat_id) ON DELETE SET NULL,
          first_run INTEGER NOT NULL DEFAULT 1, paused INTEGER NOT NULL DEFAULT 0,
          sort_order INTEGER NOT NULL DEFAULT 0, config_json TEXT NOT NULL DEFAULT '{}',
          created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL
        );
        CREATE TABLE bot_automations (
          id TEXT PRIMARY KEY, bot_id TEXT NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
          name TEXT NOT NULL, prompt TEXT NOT NULL, schedule_json TEXT NOT NULL, timezone TEXT,
          target_mode_json TEXT NOT NULL, precheck_json TEXT, enabled INTEGER NOT NULL DEFAULT 1,
          once INTEGER NOT NULL DEFAULT 0, missed_run_grace_ms INTEGER NOT NULL DEFAULT 1800000,
          next_run_at_ms INTEGER, last_run_at_ms INTEGER,
          created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL
        );
        CREATE TABLE bot_automation_runs (
          id TEXT PRIMARY KEY,
          automation_id TEXT NOT NULL REFERENCES bot_automations(id) ON DELETE CASCADE,
          bot_id TEXT NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
          trigger_type TEXT NOT NULL, status TEXT NOT NULL, scheduled_for_ms INTEGER NOT NULL,
          started_at_ms INTEGER, finished_at_ms INTEGER,
          chat_id TEXT REFERENCES chats(chat_id) ON DELETE SET NULL,
          precheck_json TEXT, summary_text TEXT, error_text TEXT,
          created_at_ms INTEGER NOT NULL
        );

        INSERT INTO providers VALUES
          ('prov-claude', 'claude', 'Claude V15', 'claude', '#d97757', 1, 0,
           '{"binaryPath":"/usr/local/bin/claude","configDir":"/cfg","allowBypassPermissions":true,"extraArgs":["--verbose"],"debugLog":true}',
           '[{"id":"e1","name":"FOO","value":"bar","enabled":true,"sensitive":false}]',
           '{"defaultModel":"claude-opus-4-6","defaultThoughtLevel":"high","customModels":[],"hiddenModels":[],"favoriteModels":[],"modelOrder":[]}',
           '{"mode":"5m"}', 1, 1000),
          ('prov-codex', 'codex', 'Codex V15', 'codex', NULL, 1, 1,
           '{"binaryPath":"codex","homePath":"","allowBypassPermissions":true,"extraArgs":[],"debugLog":false}',
           '[]', NULL, NULL, 2, 1000);
        INSERT INTO provider_secrets VALUES ('prov-claude', 'ANTHROPIC_API_KEY', X'010203', 1000);
        INSERT INTO provider_model_cache VALUES ('prov-claude', '[{"slug":"claude-opus-4-6","name":"Opus"}]', 1000);

        INSERT INTO workspaces VALUES
          ('ws-main', 'Main Repo', '/repo/main', '/repo/main', '["/extra/a"]', 'pre-trust',
           'prov-claude', 'standard', NULL, 0, 1, 0, 100, 200, NULL),
          ('ws-removed', 'Old Repo', '/repo/old', '/repo/old', '[]', 'agent-asks',
           NULL, 'standard', NULL, 0, 0, 1, 110, 300, 9000),
          ('ws-temp', 'Temp Repo', '/repo/tmp', '/repo/tmp', '[]', NULL,
           NULL, 'standard', NULL, 1, 0, 2, 120, 220, NULL),
          ('ws-bot', 'Scout Home', '/bots/scout', '/bots/scout', '[]', 'pre-trust',
           'prov-claude', 'bot_home', 'bot-1', 0, 0, 3, 130, 230, NULL);
        INSERT INTO repo_script_trust VALUES
          ('ws-main', 'pretrust', 'h1', '["h0"]', 1, '[]', 100, 200);

        INSERT INTO chats (
          chat_id, workspace_id, provider_id, provider_kind, external_chat_id, cwd, title,
          lifecycle, hibernated, pinned, chat_kind, tab_order, last_model_id,
          backend_meta_json, created_at_ms, updated_at_ms
        ) VALUES
          ('chat-main', 'ws-main', 'prov-claude', 'claude', 'ext-main', '/repo/main', 'Main Chat',
           'open', 0, 0, 'main', 0, 'claude-opus-4-6', '{}', 500, 600),
          ('chat-bot', 'ws-bot', 'prov-claude', 'claude', 'ext-bot', '/bots/scout', 'Bot Home',
           'open', 0, 0, 'main', 0, 'claude-opus-4-6', '{}', 510, 610);
        INSERT INTO transcript_item_stats (
          chat_id, seq, turn, kind, created_at_ms, is_fork_inherited, char_count
        ) VALUES ('chat-main', 0, 1, 'user_message', 550, 0, 42);

        INSERT INTO terminals VALUES
          ('term-tab', 'ws-main', NULL, 'detected:zsh', '/repo/main', 'zsh', 'Shell',
           '  Build Shell  ', 1, 0, 1000, 1100),
          ('term-drawer', 'ws-main', 'chat-main', NULL, '/repo/main', 'bash', 'Drawer',
           NULL, 0, 1, 1050, 1150);

        INSERT INTO chat_subagents VALUES
          ('chat-main', 'sub-parent', NULL, 1, 'Researcher', 'research', 'claude-opus-4-6',
           'high', 'completed', 4200, 7, 2000, 2500, 'Found root cause', NULL, 1, 0, 1, 2500),
          ('chat-main', 'sub-child', 'sub-parent', 1, 'Helper', NULL, NULL,
           NULL, 'failed', NULL, NULL, 2100, 2400, NULL, 'timed out', 0, 1, 1, 2400);
        INSERT INTO subagent_transcript_items VALUES
          ('chat-main', 'sub-parent', 0, 'si-1', 1, 'user_message',
           '{"kind":"user_message","id":"si-1","turn":1,"text":"hi","attachments":[],"createdAtMs":2010}', 2010);

        INSERT INTO remote_paired_devices VALUES
          ('dev-ios', 'pk-ios', 'iPhone 16', 'ios', '2.4.0', 1000, 5000, 4900,
           'https://push.example', 'tok-1', 'production', X'AABBCCDD',
           '["turn_finished","approval_needed"]'),
          ('dev-web', 'pk-web', 'Chrome', 'web', '3.0.0', 1200, 4000, 3900,
           NULL, NULL, NULL, NULL, '[]');

        INSERT INTO bots VALUES
          ('bot-1', 'Scout', 'scout', 'ws-bot', 'prov-claude', 'claude-opus-4-6', 'high',
           'auto', 'robot', '#3b82f6', 'chat-bot', 0, 1, 2, '{"tone":"terse"}', 3000, 3100);
        INSERT INTO bot_items VALUES
          ('item-1', 'bot-1', 1, 'chat-bot', 'Check CI', 'desc', 'done', 'working',
           NULL, NULL, '[]', 1, 3200, 3200, 3200);
        INSERT INTO bot_item_events (item_id, event_type, actor_type, payload_json, created_at_ms)
          VALUES ('item-1', 'created', 'bot', '{}', 3200);
        INSERT INTO bot_memory_history (bot_id, author_type, summary, before_text, after_text, created_at_ms)
          VALUES ('bot-1', 'bot', 'init', '', 'notes', 3200);

        INSERT INTO bot_automations VALUES
          ('auto-1', 'bot-1', 'Daily Digest', 'Summarize PRs',
           '{"type":"weekdays","hour":9,"minute":30}', 'America/Los_Angeles',
           '{"type":"homeChat"}', '{"command":"git status -s","timeoutSecs":45}',
           1, 0, 1800000, 20000, 10000, 4000, 4100),
          ('auto-2', 'bot-1', 'One-off', 'Ping',
           '{"type":"once","run_at_ms":50000}', NULL, '{"type":"newChat"}', NULL,
           0, 1, 60000, NULL, NULL, 4050, 4150);

        INSERT INTO bot_automation_runs VALUES
          ('run-1', 'auto-1', 'bot-1', 'scheduled', 'succeeded', 10000, 10050, 10500, 'chat-bot',
           '{"command":"git status -s","exitCode":0,"durationMs":15,"stdout":"ok","stderr":""}',
           'All green', NULL, 10000),
          ('run-2', 'auto-1', 'bot-1', 'manual', 'running', 11000, 11010, NULL, NULL,
           NULL, NULL, 'retrying', 11000);

        PRAGMA user_version = 15;
        PRAGMA foreign_keys = ON;
        "#,
        |db| {
            let chat_main = ChatId::from("chat-main");

            {
                let rx = db.read();

                // 1. Providers + dependent secrets/cache + recap join
                let providers = rx.list_providers()?;
                assert_eq!(providers.len(), 2);

                let claude = &providers[0];

                assert_eq!(claude.id, ProviderId::from("prov-claude"));
                assert_eq!(claude.name, "Claude V15");
                assert_eq!(claude.accent_color.as_deref(), Some("#d97757"));
                assert!(claude.enabled && !claude.is_builtin);
                assert_eq!(claude.prompt_cache_ttl, Some(PromptCacheTtl::FiveMinutes));
                assert_eq!(claude.env.len(), 1);
                assert_eq!(claude.env[0].name, "FOO");
                assert_eq!(
                    claude
                        .models
                        .as_ref()
                        .and_then(|m| m.default_model.as_deref()),
                    Some("claude-opus-4-6")
                );
                assert_eq!(claude.options.harness_type, ProviderType::Claude);
                assert_eq!(claude.options.command, "/usr/local/bin/claude");
                assert_eq!(claude.options.config_dir, "/cfg");
                assert_eq!(claude.options.args, vec!["--verbose"]);
                assert!(claude.options.debug_log);
                assert_eq!(rx.get_provider_model_cache(&claude.id)?.unwrap().len(), 1);

                // 2. Workspaces (active, removed, temp, bot_home) + search + recap
                let active_ws = rx.list_workspaces()?;

                assert_eq!(active_ws.len(), 2);
                assert_eq!(active_ws[0].id, WorkspaceId::from("ws-main"));
                assert!(active_ws[0].pinned && !active_ws[0].temporary);
                assert_eq!(active_ws[0].additional_dirs, vec!["/extra/a"]);
                assert_eq!(
                    active_ws[0].trust_policy,
                    Some(WorkspaceTrustPolicy::PreTrust)
                );
                assert_eq!(
                    active_ws[0].default_provider_id,
                    Some(ProviderId::from("prov-claude"))
                );
                assert_eq!(active_ws[1].id, WorkspaceId::from("ws-temp"));
                assert!(active_ws[1].temporary);

                let removed_ws = rx.list_removed_workspaces()?;
                assert_eq!(removed_ws.len(), 1);
                assert_eq!(removed_ws[0].id, WorkspaceId::from("ws-removed"));
                assert_eq!(
                    removed_ws[0].trust_policy,
                    Some(WorkspaceTrustPolicy::AgentAsks)
                );

                let bot_ws = rx.list_bot_home_workspaces()?;
                assert_eq!(bot_ws.len(), 1);
                assert_eq!(bot_ws[0].workspace_type, WorkspaceType::BotHome);
                assert_eq!(bot_ws[0].bot_id, Some(BotId::from("bot-1")));

                let search = rx.global_search(&GlobalSearchQuery {
                    raw_query: "Main".to_string(),
                    scope: GlobalSearchScope::All,
                    ..GlobalSearchQuery::default()
                })?;
                assert_eq!(search.workspaces.len(), 1);
                assert_eq!(search.workspaces[0].name.text, "Main Repo");
                assert_eq!(search.conversations.len(), 1);
                assert_eq!(search.conversations[0].workspace_name, "Main Repo");

                let recap = rx.query_chat_recap(&ChatRecapQuery {
                    granularity: RecapGranularity::Day,
                    start_ms: 0,
                    end_ms: 1000,
                    prev_start_ms: 0,
                    prev_end_ms: 0,
                    buckets: vec![],
                    workspace_id: None,
                    harness_filter: None,
                    include_bots: false,
                    top_sessions_limit: 10,
                })?;

                assert_eq!(recap.harnesses.len(), 1);
                assert_eq!(recap.harnesses[0].name, "Claude V15");
                assert_eq!(recap.harnesses[0].provider_type, ProviderType::Claude);
                assert_eq!(recap.workspaces.len(), 1);
                assert_eq!(recap.workspaces[0].name, "Main Repo");

                // 3. Terminals (workspace tab + chat drawer)
                let terminals = rx.list_terminals()?;

                assert_eq!(terminals.len(), 2);
                assert_eq!(terminals[0].id, TerminalId::from("term-tab"));
                assert_eq!(terminals[0].placement, TerminalPlacement::WorkspaceTab);
                assert_eq!(
                    terminals[0].profile_id,
                    Some(TerminalProfileId::from("detected:zsh"))
                );
                assert_eq!(terminals[0].custom_title.as_deref(), Some("Build Shell"));
                assert!(terminals[0].hibernated);
                assert_eq!(
                    terminals[1].placement,
                    TerminalPlacement::ChatDrawer {
                        chat_id: chat_main.clone(),
                        open: true,
                    }
                );

                assert_eq!(
                    rx.get_chat_drawer(&chat_main)?.unwrap().id,
                    TerminalId::from("term-drawer")
                );

                // 4. Subagents + child transcripts
                let subagents = rx.list_chat_subagents(&chat_main)?;
                assert_eq!(subagents.len(), 2);

                let parent = &subagents[0].summary;
                assert_eq!(parent.subagent_id, SubagentId::from("sub-parent"));
                assert_eq!(parent.agent_type.as_deref(), Some("research"));
                assert_eq!(parent.model.as_deref(), Some("claude-opus-4-6"));
                assert_eq!(parent.effort.as_deref(), Some("high"));
                assert_eq!(parent.status, SubagentStatus::Completed);
                assert_eq!(parent.tokens, Some(4200));
                assert_eq!(parent.tool_count, Some(7));
                assert_eq!(parent.last_message.as_deref(), Some("Found root cause"));
                assert!(parent.is_background && !parent.can_stop && parent.has_transcript);

                let child = &subagents[1].summary;

                assert_eq!(
                    child.parent_subagent_id,
                    Some(SubagentId::from("sub-parent"))
                );
                assert_eq!(child.status, SubagentStatus::Failed);
                assert_eq!(child.error.as_deref(), Some("timed out"));
                assert!(child.can_stop);
                assert_eq!(
                    rx.get_subagent_tail(&chat_main, &SubagentId::from("sub-parent"), 10)?
                        .items
                        .len(),
                    1
                );
            }

            // Rebind updates parent subagent_id, child parent_subagent_id, and child transcripts.
            db.rebind_subagent_id(
                &chat_main,
                &SubagentId::from("sub-parent"),
                &SubagentId::from("sub-parent-v2"),
            )?;

            let bot_id = BotId::from("bot-1");

            {
                let rx = db.read();
                let rebound = rx.list_chat_subagents(&chat_main)?;

                assert_eq!(
                    rebound[0].summary.subagent_id,
                    SubagentId::from("sub-parent-v2")
                );
                assert_eq!(
                    rebound[1].summary.parent_subagent_id,
                    Some(SubagentId::from("sub-parent-v2"))
                );
                assert_eq!(
                    rx.get_subagent_tail(&chat_main, &SubagentId::from("sub-parent-v2"), 10)?
                        .items
                        .len(),
                    1
                );

                // 5. Remote paired devices
                let devices = rx.list_remote_paired_devices()?;
                assert_eq!(devices.len(), 2);

                let ios = &devices[0];

                assert_eq!(ios.device_id, DeviceId::from("dev-ios"));
                assert_eq!(ios.public_key_b64, "pk-ios");
                assert_eq!(ios.platform, RemoteDevicePlatform::Ios);
                assert_eq!(ios.app_version, "2.4.0");
                assert_eq!(ios.paired_at_ms, 1000);
                assert_eq!(ios.last_seen_at_ms, 5000);
                assert_eq!(ios.last_hello_ms, 4900);
                assert_eq!(ios.push_endpoint.as_deref(), Some("https://push.example"));
                assert_eq!(ios.push_token.as_deref(), Some("tok-1"));
                assert_eq!(
                    ios.push_environment,
                    Some(RemotePushEnvironment::Production)
                );
                assert_eq!(ios.push_key_enc, Some(vec![0xAA, 0xBB, 0xCC, 0xDD]));
                assert_eq!(
                    ios.push_types,
                    vec![RemotePushType::TurnFinished, RemotePushType::ApprovalNeeded]
                );

                assert_eq!(
                    rx.find_remote_paired_device_by_public_key("pk-web")?
                        .unwrap()
                        .platform,
                    RemoteDevicePlatform::Web
                );

                // 6. Bots, automations, automation runs, and dependent items/memory
                let bot = rx.get_bot_by_slug("scout")?.expect("migrated bot");

                assert_eq!(bot.id, bot_id);
                assert_eq!(bot.name, "Scout");
                assert_eq!(bot.workspace_id, WorkspaceId::from("ws-bot"));
                assert_eq!(bot.provider_id, ProviderId::from("prov-claude"));
                assert_eq!(bot.model_override.as_deref(), Some("claude-opus-4-6"));
                assert_eq!(bot.thought_level_override.as_deref(), Some("high"));
                assert_eq!(bot.permission_mode.as_deref(), Some("auto"));
                assert_eq!(bot.avatar_emoji.as_deref(), Some("robot"));
                assert_eq!(bot.avatar_color.as_deref(), Some("#3b82f6"));
                assert_eq!(bot.home_chat_id, Some(ChatId::from("chat-bot")));
                assert!(!bot.first_run && bot.paused);
                assert_eq!(bot.sort_order, 2);
                assert_eq!(bot.config["tone"], "terse");

                assert_eq!(rx.list_bot_automations(Some(&bot_id))?.len(), 2);

                let due = rx.list_due_bot_automations(25_000)?;
                assert_eq!(due.len(), 1);

                let auto_1 = &due[0];

                assert_eq!(auto_1.id, BotAutomationId::from("auto-1"));
                assert_eq!(
                    auto_1.schedule,
                    BotAutomationSchedule::Weekdays {
                        hour: 9,
                        minute: 30
                    }
                );
                assert_eq!(auto_1.timezone.as_deref(), Some("America/Los_Angeles"));
                assert_eq!(auto_1.target_mode, BotAutomationTargetMode::HomeChat);
                assert_eq!(
                    auto_1.precheck,
                    Some(BotAutomationPrecheck {
                        command: "git status -s".to_string(),
                        timeout_secs: 45,
                        cwd: None,
                        mode: BotScriptMode::ExitCode,
                    })
                );
                assert_eq!(auto_1.next_run_at_ms, Some(20_000));
                assert_eq!(auto_1.last_run_at_ms, Some(10_000));

                let runs = rx.list_bot_automation_runs(&BotAutomationId::from("auto-1"), 10)?;
                assert_eq!(runs.len(), 2);
                assert_eq!(runs[0].id, BotAutomationRunId::from("run-2"));
                assert_eq!(runs[0].trigger_type, BotAutomationTriggerType::Manual);
                assert_eq!(runs[0].status, BotAutomationRunStatus::Running);
                assert_eq!(runs[0].error_text.as_deref(), Some("retrying"));

                let run_1 = &runs[1];

                assert_eq!(run_1.id, BotAutomationRunId::from("run-1"));
                assert_eq!(run_1.status, BotAutomationRunStatus::Succeeded);
                assert_eq!(run_1.chat_id, Some(ChatId::from("chat-bot")));
                assert_eq!(run_1.summary_text.as_deref(), Some("All green"));
                assert_eq!(
                    run_1.precheck,
                    Some(BotAutomationPrecheckResult {
                        command: "git status -s".to_string(),
                        exit_code: Some(0),
                        timed_out: false,
                        duration_ms: 15,
                        stdout: "ok".to_string(),
                        stderr: String::new(),
                        truncated: false,
                        error: None,
                    })
                );

                assert_eq!(rx.list_non_terminal_bot_automation_runs()?.len(), 1);
                assert_eq!(
                    rx.list_bot_items(Some(&bot_id), None, None)?[0].status,
                    BotItemStatus::Working
                );
                assert_eq!(rx.list_bot_memory_history(&bot_id, 10)?.len(), 1);
            }

            // Handshake anti-replay check on migrated paired device.
            assert!(
                !db.update_remote_paired_device_handshake(&RemoteDeviceHandshakeUpdate {
                    device_id: DeviceId::from("dev-ios"),
                    name: "Replay".to_string(),
                    platform: RemoteDevicePlatform::Ios,
                    app_version: "2.4.1".to_string(),
                    last_seen_at_ms: 5100,
                    last_hello_ms: 4900,
                })?
            );

            // 7. Post-migration FK enforcement & cross-table updates
            db.update_bot(
                &bot_id,
                BotRecordPatch {
                    name: Some("Scout V16".to_string()),
                    ..BotRecordPatch::default()
                },
                5000,
            )?;

            assert_eq!(
                db.read()
                    .get_workspace(&WorkspaceId::from("ws-bot"))?
                    .unwrap()
                    .name,
                "Scout V16"
            );

            // Deleting chat-bot nulls both bots.home_chat_id and bot_automation_runs.chat_id.
            db.delete_chat(&ChatId::from("chat-bot"), &ChatDeleteOptions::default())?;

            {
                let rx = db.read();
                assert_eq!(rx.get_bot(&bot_id)?.unwrap().home_chat_id, None);
                assert_eq!(
                    rx.get_bot_automation_run(&BotAutomationRunId::from("run-1"))?
                        .unwrap()
                        .chat_id,
                    None
                );
            }

            // Deleting prov-claude is rejected by ON DELETE RESTRICT while bot-1 references it.
            assert!(
                db.delete_provider(&ProviderId::from("prov-claude"))
                    .expect_err("bots.provider_id RESTRICT must reject delete")
                    .is_constraint_violation()
            );

            // Deleting bot-1 cascades its workspace and allows deleting prov-claude, nulling ws-main.
            db.delete_bot(&bot_id)?;
            assert!(db.delete_provider(&ProviderId::from("prov-claude"))?);
            assert_eq!(
                db.read()
                    .get_workspace(&WorkspaceId::from("ws-main"))?
                    .unwrap()
                    .default_provider_id,
                None
            );

            Ok(())
        },
    );

    let raw = Connection::open(&db_path).expect("open migrated db");
    let mut fk_stmt = raw.prepare("PRAGMA foreign_key_check").unwrap();

    let fk_violations: Vec<String> = fk_stmt
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(fk_violations.is_empty(), "FK violations: {fk_violations:?}");
}

#[test]
fn upgrades_v16_external_chat_cache_to_v17_preserving_rows_and_allowing_all_harness_types() {
    use nmd_base::id::ExternalChatId;
    use nmd_protocol::provider::HarnessType;
    use nmd_storage::records::ExternalChatCacheRecord;

    run_migration_roundtrip(
        "upgrade-v16-v17.db",
        |db| {
            db.upsert_external_chat_cache(&[ExternalChatCacheRecord {
                file_path: "/tmp/claude-1.jsonl".to_string(),
                source: HarnessType::Claude,
                provider_type: HarnessType::Claude,
                external_chat_id: ExternalChatId::from("ext-1"),
                mtime_ms: 1_700_000_000_000,
                size_bytes: 2048,
                cwd: Some("/repo".to_string()),
                title: "Existing Claude Cache".to_string(),
                preview_snippet: Some("hello".to_string()),
                message_count: 3,
                created_at_ms: 1_000,
                updated_at_ms: 2_000,
                skipped: false,
                cached_at_ms: 3_000,
            }])?;

            Ok(())
        },
        "DROP TABLE external_chat_cache;
         CREATE TABLE external_chat_cache (
           file_path        TEXT PRIMARY KEY,
           source           TEXT NOT NULL CHECK (source IN ('antigravity', 'claude', 'codex', 'acp')),
           provider_kind    TEXT NOT NULL CHECK (provider_kind IN ('antigravity', 'claude', 'codex', 'dsh', 'acp')),
           external_chat_id TEXT NOT NULL,
           mtime_ms         INTEGER NOT NULL,
           size_bytes       INTEGER NOT NULL,
           cwd              TEXT,
           title            TEXT NOT NULL,
           preview_snippet  TEXT,
           message_count    INTEGER NOT NULL DEFAULT 0,
           created_at_ms    INTEGER NOT NULL,
           updated_at_ms    INTEGER NOT NULL,
           skipped          INTEGER NOT NULL DEFAULT 0 CHECK (skipped IN (0, 1)),
           cached_at_ms     INTEGER NOT NULL
         );
         INSERT INTO external_chat_cache (
           file_path, source, provider_kind, external_chat_id, mtime_ms, size_bytes,
           cwd, title, preview_snippet, message_count, created_at_ms, updated_at_ms,
           skipped, cached_at_ms
         ) VALUES (
           '/tmp/claude-1.jsonl', 'claude', 'claude', 'ext-1', 1700000000000, 2048,
           '/repo', 'Existing Claude Cache', 'hello', 3, 1000, 2000, 0, 3000
         );
         PRAGMA user_version = 16;",
        |db| {
            let existing = db.read().list_external_chat_cache(None)?;
            assert_eq!(existing.len(), 1);
            assert_eq!(existing[0].title, "Existing Claude Cache");
            assert_eq!(existing[0].source, HarnessType::Claude);

            db.upsert_external_chat_cache(&[ExternalChatCacheRecord {
                file_path: "/tmp/dsh-1.jsonl".to_string(),
                source: HarnessType::Dsh,
                provider_type: HarnessType::Dsh,
                external_chat_id: ExternalChatId::from("dsh-ext-1"),
                mtime_ms: 1_700_000_001_000,
                size_bytes: 512,
                cwd: Some("/repo".to_string()),
                title: "DSH Session".to_string(),
                preview_snippet: None,
                message_count: 1,
                created_at_ms: 4_000,
                updated_at_ms: 5_000,
                skipped: false,
                cached_at_ms: 6_000,
            }])?;

            let dsh_rows = db.read().list_external_chat_cache(Some(HarnessType::Dsh))?;
            assert_eq!(dsh_rows.len(), 1);
            assert_eq!(dsh_rows[0].title, "DSH Session");

            Ok(())
        },
    );
}

#[test]
fn legacy_v16_provider_payload_preserves_encrypted_custom_api_key_through_save_roundtrip() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("legacy-secret.db");
    let cipher = SecretCipher::new(&[0x5Au8; 32]);

    // Seed a real encrypted secret for custom_api_key alongside a provider row.
    {
        let (db, ()) = Database::open_and_hydrate(&db_path, |db| {
            let mut initial = make_claude_provider("prov-legacy-secret");

            initial
                .options
                .set_custom_api(Some(ProviderApiConfig::with_plaintext_key(
                    "https://proxy.example/v1",
                    "sk-super-secret",
                )));

            db.save_provider_with_secrets(&initial, &cipher, 1_000)?;

            Ok(())
        })
        .expect("seed initial secret");
        drop(db);
    }

    // Overwrite `payload_json` with legacy v16 `"driver"+"config"` format to simulate an existing DB.
    let legacy_payload = r##"{
        "id": "prov-legacy-secret",
        "name": "Claude Legacy",
        "icon": "claude",
        "accentColor": "#d97757",
        "enabled": true,
        "isBuiltin": false,
        "driver": "claude",
        "config": {
            "binaryPath": "claude",
            "configDir": "/legacy/cfg",
            "allowBypassPermissions": true,
            "extraArgs": [],
            "debugLog": false,
            "customApi": {
                "endpoint": "https://proxy.example/v1",
                "apiKeyRedacted": true
            }
        },
        "env": [],
        "sortOrder": 1
    }"##;

    let raw = Connection::open(&db_path).expect("open raw");

    raw.execute(
        "UPDATE providers SET payload_json = ?1 WHERE id = 'prov-legacy-secret'",
        [legacy_payload],
    )
    .expect("overwrite legacy payload");

    drop(raw);

    let (_db, ()) = Database::open_and_hydrate(&db_path, |db| {
        let loaded = db
            .read()
            .get_provider_redacted(&ProviderId::from("prov-legacy-secret"))?
            .expect("provider exists");
        assert_eq!(loaded.options.config_dir, "/legacy/cfg");
        assert!(loaded.options.custom_api().unwrap().is_redacted());

        // Saving the redacted provider back must NOT wipe the stored encrypted API key.
        let saved = db.save_provider_with_secrets(&loaded, &cipher, 2_000)?;
        assert!(!saved.secrets_changed);

        let resolved = db
            .read()
            .resolve_provider_secrets(&saved.redacted, &cipher)?;
        assert_eq!(resolved.custom_api_key.as_deref(), Some("sk-super-secret"));

        Ok(())
    })
    .expect("verify legacy roundtrip");
}
