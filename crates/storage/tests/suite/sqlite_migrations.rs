use std::collections::HashSet;

use nmd_base::id::{BlobId, ChatId, TerminalId, TerminalProfileId, WorkspaceId};
use nmd_protocol::chat::{ChatBackendMeta, ExternalImportMeta, StoredComposerDraft};
use nmd_protocol::remote::RemoteDevicePlatform;
use nmd_protocol::workspace::{ChatLifecycle, ExternalChatSource};
use nmd_storage::Database;
use nmd_storage::mcp::McpServerScope;
use nmd_storage::records::{
    ChatDeleteOptions, ChatListFilter, GlobalSearchQuery, GlobalSearchScope, RepoScriptTrustRecord,
    TerminalPlacement,
};
use nmd_storage::secret_cipher::SecretCipher;
use rusqlite::Connection;
use tempfile::tempdir;

use super::sqlite_fixtures::{
    make_assistant_item, make_blob_ref, make_chat, make_claude_provider, make_paired_device,
    make_stdio_mcp, make_terminal, make_user_item, make_workspace, run_migration_roundtrip,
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
            let mut untitled = make_chat("chat-untitled", "ws-title", None);
            untitled.title = "New Chat".to_string();
            db.upsert_chat(&untitled)?;
            let mut named = make_chat("chat-named", "ws-title", None);
            named.title = "Existing Auto Title".to_string();
            db.upsert_chat(&named)?;

            Ok(())
        },
        "ALTER TABLE chats DROP COLUMN custom_title; PRAGMA user_version = 3;",
        |db| {
            let untitled_id = ChatId::from("chat-untitled");
            let migrated_untitled = db.read().get_chat(&untitled_id)?.expect("untitled chat");
            assert_eq!(migrated_untitled.title, "");
            assert_eq!(migrated_untitled.custom_title, None);
            assert_eq!(migrated_untitled.effective_title(), "");

            let migrated_named = db
                .read()
                .get_chat(&ChatId::from("chat-named"))?
                .expect("named chat");
            assert_eq!(migrated_named.title, "Existing Auto Title");
            assert_eq!(migrated_named.custom_title, None);
            assert_eq!(migrated_named.effective_title(), "Existing Auto Title");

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

            db.upsert_remote_paired_device(&make_paired_device(
                "dev-v1",
                "pub-v1",
                "iPad",
                RemoteDevicePlatform::Ipados,
                "1.0.0",
                100,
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
           chat_id            TEXT NOT NULL REFERENCES chats(chat_id) ON DELETE CASCADE,
           subagent_id        TEXT NOT NULL,
           group_id           TEXT NOT NULL DEFAULT '',
           parent_subagent_id TEXT,
           turn               INTEGER NOT NULL DEFAULT 0,
           label              TEXT NOT NULL,
           agent_type         TEXT,
           model              TEXT,
           effort             TEXT,
           status             TEXT NOT NULL,
           tokens             INTEGER,
           started_at_ms      INTEGER NOT NULL,
           settled_at_ms      INTEGER,
           last_message       TEXT,
           can_stop           INTEGER NOT NULL DEFAULT 0,
           has_transcript     INTEGER NOT NULL DEFAULT 1,
           updated_at_ms      INTEGER NOT NULL,
           PRIMARY KEY (chat_id, subagent_id)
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
            let subagents = db.read().list_chat_subagents(&ChatId::from("chat-v1"))?;
            let devices = db.read().list_remote_paired_devices()?;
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
        assert_eq!(db.read().count_deleted_tombstones()?, 1);
        assert_eq!(
            db.read().count_deleted_tombstones()?,
            db.read().get_storage_stats()?.deleted_tombstone_count
        );

        // Empty chat matches contiguous len 0, not 1.
        assert!(
            db.read()
                .transcript_matches_contiguous_len(&chat.chat_id, 0)?
        );
        assert!(
            !db.read()
                .transcript_matches_contiguous_len(&chat.chat_id, 1)?
        );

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

        assert!(
            db.read()
                .transcript_matches_contiguous_len(&chat.chat_id, 2)?
        );
        assert!(
            !db.read()
                .transcript_matches_contiguous_len(&chat.chat_id, 3)?
        );
        assert_eq!(
            db.read().list_referenced_blob_ids()?,
            HashSet::from([blob_0.clone(), blob_1])
        );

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
                (2, make_user_item("u2", 2, "second", vec![], 30)),
            ],
        )?;

        assert!(
            db.read()
                .transcript_matches_contiguous_len(&chat.chat_id, 3)?
        );
        assert_eq!(
            db.read().list_referenced_blob_ids()?,
            HashSet::from([blob_0.clone(), blob_2])
        );

        // Combined truncate_from_seq=1 + upsert at seq=1 drops old seq 1 & 2 atomically.
        db.apply_transcript_delta(
            &chat.chat_id,
            Some(1),
            &[(
                1,
                make_user_item("u1-rewound", 2, "rewound prompt", vec![], 40),
            )],
        )?;

        let tail = db.read().get_transcript_tail(&chat.chat_id, 10)?;
        assert_eq!(tail.total_items, 2);
        assert_eq!(tail.items[0].id().as_str(), "u0");
        assert_eq!(tail.items[1].id().as_str(), "u1-rewound");
        assert_eq!(
            db.read().list_referenced_blob_ids()?,
            HashSet::from([blob_0])
        );

        // Gap in seq numbers must fail the contiguous length check.
        db.upsert_transcript_item(
            &chat.chat_id,
            5,
            &make_user_item("u5", 3, "sparse", vec![], 50),
        )?;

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

        db.upsert_terminal(&make_terminal(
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

        let remaining_ws: Vec<String> = db
            .read()
            .list_workspaces()?
            .into_iter()
            .map(|ws| ws.id.to_string())
            .collect();

        assert_eq!(remaining_ws, vec!["ws-perm", "ws-temp-keep"]);
        assert!(
            !db.read()
                .get_workspace(&WorkspaceId::from("ws-temp-keep"))?
                .unwrap()
                .temporary
        );
        assert!(db.read().get_chat(&ChatId::from("chat-keep"))?.is_some());
        assert!(db.read().get_chat(&ChatId::from("chat-drop"))?.is_none());
        assert!(db.read().list_terminals()?.is_empty());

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
                &[make_user_item(
                    "u-v10-1",
                    1,
                    "Persisted message",
                    vec![],
                    7_500,
                )],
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
            assert_eq!(
                db.read()
                    .get_chat(&ChatId::from("chat-empty"))?
                    .unwrap()
                    .last_activity_at_ms,
                None
            );
            assert_eq!(
                db.read()
                    .get_chat(&ChatId::from("chat-active"))?
                    .unwrap()
                    .last_activity_at_ms,
                Some(7_500)
            );
            assert_eq!(
                db.read()
                    .get_chat(&ChatId::from("chat-external"))?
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

        let user = |id: &str, turn: u32, text: &str| {
            make_user_item(id, turn, text, vec![], u64::from(turn) * 1000)
        };

        db.append_transcript_items(
            &ChatId::from("chat-1"),
            0,
            &[
                user("u1", 1, "first prompt"),
                make_assistant_item("a1", 1, "reply 1", None, false, 1001),
                user("u2", 2, "  second\nline two  "),
                user("u3", 3, "   "),
                user("u4", 4, "second\nline two"),
                user("u5", 5, "first prompt"),
                user("u6", 6, "latest prompt"),
                user("u7", 7, "latest prompt"),
            ],
        )?;

        db.append_transcript_items(&ChatId::from("chat-2"), 0, &[user("o1", 1, "other chat")])?;

        let c1 = ChatId::from("chat-1");

        assert_eq!(
            db.read().get_recent_user_prompts(&c1, 20)?,
            vec![
                "first prompt",
                "second\nline two",
                "first prompt",
                "latest prompt",
            ]
        );
        assert_eq!(
            db.read().get_recent_user_prompts(&c1, 2)?,
            vec!["first prompt", "latest prompt"]
        );
        assert!(db.read().get_recent_user_prompts(&c1, 0)?.is_empty());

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
            let workspaces = db.read().list_workspaces()?;
            assert_eq!(workspaces.len(), 1);
            assert_eq!(workspaces[0].id, WorkspaceId::from("ws-v11"));
            assert!(db.read().list_removed_workspaces()?.is_empty());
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

        let mut term = make_terminal(
            "term-keep",
            ws.id.as_str(),
            TerminalPlacement::WorkspaceTab,
            &ws.root_path,
            "pwsh",
            "Shell",
        );
        term.profile_id = Some(TerminalProfileId::from("default"));
        term.created_at_ms = 1_000;
        term.updated_at_ms = 1_000;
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
        assert!(db.read().list_workspaces()?.is_empty());
        assert_eq!(db.read().list_removed_workspaces()?.len(), 1);
        assert!(db.read().list_chats(&ChatListFilter::default())?.is_empty());
        assert!(db.read().list_terminals()?.is_empty());
        assert!(db.read().list_drafts()?.is_empty());
        assert!(db.read().list_repo_script_trusts(None)?.is_empty());
        let active_mcp = db.read().list_mcp_servers(&cipher)?;
        assert_eq!(active_mcp.len(), 1);
        assert_eq!(active_mcp[0].id.as_str(), "mcp-global");

        let stats = db.read().get_storage_stats()?;
        assert_eq!(stats.workspace_count, 0);
        assert_eq!(stats.transcript_item_count, 1);
        assert!(db.read().list_referenced_blob_ids()?.contains(&blob_id));

        let hidden_search = db.read().global_search(&needle_query)?;
        assert!(hidden_search.workspaces.is_empty());
        assert!(hidden_search.conversations.is_empty());

        // Targeted workspace reads still see every preserved record.
        assert_eq!(
            db.read()
                .list_chats(&ChatListFilter {
                    workspace_id: Some(ws.id.clone()),
                    include_archived: true,
                    ..ChatListFilter::default()
                })?
                .len(),
            1
        );
        assert_eq!(db.read().list_workspace_terminals(&ws.id)?.len(), 1);
        assert_eq!(db.read().list_workspace_drafts(&ws.id)?.len(), 1);
        assert_eq!(
            db.read().list_workspace_mcp_servers(&ws.id, &cipher)?.len(),
            1
        );
        assert_eq!(
            db.read()
                .list_workspace_repo_script_trusts(&ws.id, None)?
                .len(),
            1
        );

        // 2. Restore the workspace and verify all child data & search immediately reappear.
        let mut restored_ws = ws.clone();
        restored_ws.name = "Restored Repo".to_string();
        restored_ws.updated_at_ms = 10_000;
        assert!(db.restore_workspace(&restored_ws)?);

        let active_workspaces = db.read().list_workspaces()?;
        assert_eq!(active_workspaces.len(), 1);
        assert_eq!(active_workspaces[0].id, ws.id);
        assert_eq!(active_workspaces[0].name, "Restored Repo");
        assert!(db.read().list_removed_workspaces()?.is_empty());
        assert_eq!(db.read().list_chats(&ChatListFilter::default())?.len(), 1);
        assert_eq!(db.read().list_terminals()?.len(), 1);
        assert_eq!(db.read().list_drafts()?.len(), 1);
        assert_eq!(db.read().list_mcp_servers(&cipher)?.len(), 2);
        assert_eq!(db.read().list_repo_script_trusts(None)?.len(), 1);

        let restored_search = db.read().global_search(&needle_query)?;
        assert_eq!(restored_search.conversations.len(), 1);
        assert_eq!(restored_search.conversations[0].chat_id, chat.chat_id);

        // 3. Hard delete purges everything permanently.
        let deleted_chats = db.delete_workspace(&ws.id)?;
        assert_eq!(deleted_chats, vec![chat.chat_id]);
        assert!(db.read().list_workspaces()?.is_empty());
        assert!(db.read().list_removed_workspaces()?.is_empty());
        assert!(db.read().list_referenced_blob_ids()?.is_empty());

        Ok(())
    })
    .unwrap();
}
