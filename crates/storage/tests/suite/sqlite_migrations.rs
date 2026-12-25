use std::collections::HashSet;

use nmd_base::id::{
    BlobId, ChatId, DeviceId, McpServerId, TerminalId, TerminalProfileId, TranscriptItemId,
    WorkspaceId,
};
use nmd_protocol::chat::{
    AssistantMessageItem, BlobRef, StoredComposerDraft, TranscriptItem, UserMessageItem,
};
use nmd_protocol::remote::RemoteDevicePlatform;
use nmd_protocol::workspace::ChatLifecycle;
use nmd_storage::mcp::{McpServerConfig, McpServerScope, McpTransportConfig};
use nmd_storage::records::{
    ChatDeleteOptions, ChatListFilter, RepoScriptTrustRecord, StoredRemotePairedDevice,
    TerminalPlacement, TerminalRecord,
};
use nmd_storage::secret_cipher::SecretCipher;
use nmd_storage::{CURRENT_SCHEMA_VERSION, Database};
use rusqlite::Connection;
use tempfile::tempdir;

use super::sqlite_fixtures::{make_chat, make_claude_provider, make_workspace};

#[test]
fn upgrades_v2_database_to_v3_with_terminals_table() {
    let dir = tempdir().expect("temp dir");
    let db_path = dir.path().join("upgrade-v2-v3.db");

    {
        let db = Database::open(&db_path).unwrap();
        drop(db);
        let raw = Connection::open(&db_path).unwrap();
        raw.execute_batch("DROP TABLE terminals; PRAGMA user_version = 2;")
            .unwrap();
    }

    let (_upgraded, (version, terminals)) = Database::open_and_hydrate(&db_path, |db| {
        Ok((db.read().schema_version()?, db.read().list_terminals()?))
    })
    .unwrap();
    assert_eq!(version, CURRENT_SCHEMA_VERSION);
    assert!(terminals.is_empty());
}

#[test]
fn orthogonal_chat_titles_and_v3_to_v4_migration() {
    let dir = tempdir().expect("temp dir");
    let db_path = dir.path().join("chat-titles-v4.db");

    {
        let (db, ()) = Database::open_and_hydrate(&db_path, |db| {
            db.upsert_workspace(&make_workspace("ws-title", "/repo", None), None)?;
            let mut untitled = make_chat("chat-untitled", "ws-title", None);
            untitled.title = "New Chat".to_string();
            db.upsert_chat(&untitled)?;
            let mut named = make_chat("chat-named", "ws-title", None);
            named.title = "Existing Auto Title".to_string();
            db.upsert_chat(&named)?;

            Ok(())
        })
        .unwrap();
        drop(db);

        // Simulate a v3 database without custom_title and with the legacy "New Chat" sentinel.
        let raw = Connection::open(&db_path).unwrap();
        raw.execute_batch("ALTER TABLE chats DROP COLUMN custom_title; PRAGMA user_version = 3;")
            .unwrap();
    }

    let _ = Database::open_and_hydrate(&db_path, |db| {
        assert_eq!(db.read().schema_version().unwrap(), CURRENT_SCHEMA_VERSION);

        let migrated_untitled = db
            .read()
            .get_chat(&ChatId::from("chat-untitled"))
            .unwrap()
            .expect("untitled chat exists");
        assert_eq!(migrated_untitled.title, "");
        assert_eq!(migrated_untitled.custom_title, None);
        assert_eq!(migrated_untitled.effective_title(), "");

        let migrated_named = db
            .read()
            .get_chat(&ChatId::from("chat-named"))
            .unwrap()
            .expect("named chat exists");
        assert_eq!(migrated_named.title, "Existing Auto Title");
        assert_eq!(migrated_named.custom_title, None);
        assert_eq!(migrated_named.effective_title(), "Existing Auto Title");

        // Auto title update sets title without creating a custom_title override.
        let auto_1 = db
            .update_chat_auto_title(&ChatId::from("chat-untitled"), "First Harness Title", 1000)
            .unwrap()
            .expect("updated chat");
        assert_eq!(auto_1.title, "First Harness Title");
        assert_eq!(auto_1.custom_title, None);
        assert_eq!(auto_1.effective_title(), "First Harness Title");

        // User rename writes custom_title while preserving the harness title column orthogonally.
        let pinned = db
            .rename_chat(&ChatId::from("chat-untitled"), Some("Pinned Tab"), 2000)
            .unwrap()
            .expect("renamed chat");
        assert_eq!(pinned.title, "First Harness Title");
        assert_eq!(pinned.custom_title.as_deref(), Some("Pinned Tab"));
        assert_eq!(pinned.effective_title(), "Pinned Tab");

        // Subsequent harness auto title updates title without overwriting custom_title or
        // regressing updated_at_ms when an upstream event provides an older timestamp.
        let auto_2 = db
            .update_chat_auto_title(&ChatId::from("chat-untitled"), "Later Harness Title", 1500)
            .unwrap()
            .expect("auto updated while locked");
        assert_eq!(auto_2.title, "Later Harness Title");
        assert_eq!(auto_2.custom_title.as_deref(), Some("Pinned Tab"));
        assert_eq!(auto_2.effective_title(), "Pinned Tab");
        assert_eq!(auto_2.updated_at_ms, 2000);

        // Clearing custom_title restores the latest harness auto title immediately.
        let unlocked = db
            .rename_chat(&ChatId::from("chat-untitled"), None, 4000)
            .unwrap()
            .expect("unlocked chat");
        assert_eq!(unlocked.title, "Later Harness Title");
        assert_eq!(unlocked.custom_title, None);
        assert_eq!(unlocked.effective_title(), "Later Harness Title");

        Ok(())
    })
    .unwrap();
}

#[test]
fn upgrades_v1_through_v8_preserving_subagent_children_and_fk_integrity() {
    let dir = tempdir().expect("temp dir");
    let db_path = dir.path().join("upgrade-v1-v8.db");

    {
        let (db, ()) = Database::open_and_hydrate(&db_path, |db| {
            db.upsert_workspace(&make_workspace("ws-v1", "/repo/v1", None), None)?;
            db.upsert_chat(&make_chat("chat-v1", "ws-v1", None))?;

            db.upsert_remote_paired_device(&StoredRemotePairedDevice {
                device_id: DeviceId::from("dev-v1"),
                public_key_b64: "pub-v1".to_string(),
                name: "iPad".to_string(),
                platform: RemoteDevicePlatform::Ipados,
                app_version: "1.0.0".to_string(),
                paired_at_ms: 100,
                last_seen_at_ms: 100,
                last_hello_ms: 100,
                push_endpoint: None,
                push_token: None,
                push_environment: None,
                push_key_enc: None,
                push_types: Vec::new(),
            })?;

            Ok(())
        })
        .unwrap();
        drop(db);

        // Downgrade the schema to v1 with a subagent row + child transcript row so the v1->v2
        // table rebuild and v5->v6 remote table rebuild must execute cleanly with FK checks.
        let raw = Connection::open(&db_path).unwrap();

        raw.execute_batch(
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
        )
        .unwrap();
    }

    let (upgraded, (version, subagents, devices)) = Database::open_and_hydrate(&db_path, |db| {
        Ok((
            db.read().schema_version()?,
            db.read().list_chat_subagents(&ChatId::from("chat-v1"))?,
            db.read().list_remote_paired_devices()?,
        ))
    })
    .expect("v1 -> v8 migration must succeed");

    assert_eq!(version, CURRENT_SCHEMA_VERSION);
    assert_eq!(subagents.len(), 1);
    assert_eq!(subagents[0].summary.label, "Legacy Worker");
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].name, "iPad");

    drop(upgraded);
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
        assert_eq!(db.read().count_deleted_tombstones().unwrap(), 0);
        let ws = make_workspace("ws-delta", "/repo/delta", None);
        db.upsert_workspace(&ws, None).unwrap();
        let chat = make_chat("chat-delta", "ws-delta", None);
        db.upsert_chat(&chat).unwrap();

        // Tombstone count matches storage stats across inserts and clears.
        let tombstone_chat = make_chat("chat-tomb", "ws-delta", None);
        db.upsert_chat(&tombstone_chat).unwrap();
        db.delete_chat(&tombstone_chat.chat_id, &ChatDeleteOptions::default())
            .unwrap();
        assert_eq!(db.read().count_deleted_tombstones().unwrap(), 1);
        assert_eq!(
            db.read().count_deleted_tombstones().unwrap(),
            db.read()
                .get_storage_stats()
                .unwrap()
                .deleted_tombstone_count
        );

        // Empty chat matches contiguous len 0, not 1.
        assert!(
            db.read()
                .transcript_matches_contiguous_len(&chat.chat_id, 0)
                .unwrap()
        );
        assert!(
            !db.read()
                .transcript_matches_contiguous_len(&chat.chat_id, 1)
                .unwrap()
        );

        let blob_0 = BlobId::from("1".repeat(64));
        let blob_1 = BlobId::from("2".repeat(64));
        let blob_2 = BlobId::from("3".repeat(64));

        let item_0 = TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u0"),
            turn: 1,
            text: "first".to_string(),
            attachments: vec![BlobRef {
                blob_id: blob_0.clone(),
                media_type: "image/png".to_string(),
                byte_length: 10,
            }],
            references: None,
            created_at_ms: 10,
        }));

        let item_1 = TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from("a1"),
            turn: 1,
            text: "initial reply".to_string(),
            images: Some(vec![BlobRef {
                blob_id: blob_1.clone(),
                media_type: "image/png".to_string(),
                byte_length: 12,
            }]),
            async_questions: None,
            streaming: true,
            created_at_ms: 20,
        }));

        // Incremental append into an empty chat.
        db.apply_transcript_delta(&chat.chat_id, None, &[(0, item_0), (1, item_1)])
            .unwrap();

        assert!(
            db.read()
                .transcript_matches_contiguous_len(&chat.chat_id, 2)
                .unwrap()
        );
        assert!(
            !db.read()
                .transcript_matches_contiguous_len(&chat.chat_id, 3)
                .unwrap()
        );
        assert_eq!(
            db.read().list_referenced_blob_ids().unwrap(),
            HashSet::from([blob_0.clone(), blob_1])
        );

        // Update seq 1 in place (replacing its image ref with blob_2) and append seq 2 without
        // touching seq 0.
        let item_1_updated = TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from("a1"),
            turn: 1,
            text: "updated reply".to_string(),
            images: Some(vec![BlobRef {
                blob_id: blob_2.clone(),
                media_type: "image/png".to_string(),
                byte_length: 14,
            }]),
            async_questions: None,
            streaming: false,
            created_at_ms: 20,
        }));

        let item_2 = TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u2"),
            turn: 2,
            text: "second".to_string(),
            attachments: Vec::new(),
            references: None,
            created_at_ms: 30,
        }));
        db.apply_transcript_delta(&chat.chat_id, None, &[(1, item_1_updated), (2, item_2)])
            .unwrap();

        assert!(
            db.read()
                .transcript_matches_contiguous_len(&chat.chat_id, 3)
                .unwrap()
        );
        assert_eq!(
            db.read().list_referenced_blob_ids().unwrap(),
            HashSet::from([blob_0.clone(), blob_2])
        );

        // Combined truncate_from_seq=1 + upsert at seq=1 drops old seq 1 & 2 (and blob_2) atomically.
        let replacement_1 = TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u1-rewound"),
            turn: 2,
            text: "rewound prompt".to_string(),
            attachments: Vec::new(),
            references: None,
            created_at_ms: 40,
        }));
        db.apply_transcript_delta(&chat.chat_id, Some(1), &[(1, replacement_1)])
            .unwrap();

        let tail = db.read().get_transcript_tail(&chat.chat_id, 10).unwrap();
        assert_eq!(tail.total_items, 2);
        assert_eq!(tail.items[0].id().as_str(), "u0");
        assert_eq!(tail.items[1].id().as_str(), "u1-rewound");
        assert_eq!(
            db.read().list_referenced_blob_ids().unwrap(),
            HashSet::from([blob_0])
        );

        // Gap in seq numbers must fail the contiguous length check.
        let sparse_item = TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u5"),
            turn: 3,
            text: "sparse".to_string(),
            attachments: Vec::new(),
            references: None,
            created_at_ms: 50,
        }));
        db.upsert_transcript_item(&chat.chat_id, 5, &sparse_item)
            .unwrap();

        assert!(
            !db.read()
                .transcript_matches_contiguous_len(&chat.chat_id, 3)
                .unwrap()
        );

        Ok(())
    })
    .unwrap();
}

#[test]
fn temporary_workspaces_activate_and_purge_cascade() {
    let _ = Database::open_in_memory_and_hydrate(|db| {
        let mut perm_ws = make_workspace("ws-perm", "/repo/perm", None);
        let mut temp_keep = make_workspace("ws-temp-keep", "/repo/temp-keep", None);
        let mut temp_drop = make_workspace("ws-temp-drop", "/repo/temp-drop", None);
        perm_ws.temporary = false;
        temp_keep.temporary = true;
        temp_drop.temporary = true;
        db.upsert_workspace(&perm_ws, None).unwrap();
        db.upsert_workspace(&temp_keep, None).unwrap();
        db.upsert_workspace(&temp_drop, None).unwrap();

        let chat_perm = make_chat("chat-perm", "ws-perm", None);
        let chat_keep = make_chat("chat-keep", "ws-temp-keep", None);
        let chat_drop = make_chat("chat-drop", "ws-temp-drop", None);
        db.upsert_chat(&chat_perm).unwrap();
        db.upsert_chat(&chat_keep).unwrap();
        db.upsert_chat(&chat_drop).unwrap();

        let term_drop = TerminalRecord {
            id: TerminalId::from("term-drop"),
            workspace_id: WorkspaceId::from("ws-temp-drop"),
            placement: TerminalPlacement::WorkspaceTab,
            profile_id: None,
            cwd: "/repo/temp-drop".to_string(),
            shell: "pwsh".to_string(),
            title: "Temp Shell".to_string(),
            custom_title: None,
            hibernated: false,
            created_at_ms: 100,
            updated_at_ms: 100,
        };
        db.upsert_terminal(&term_drop).unwrap();

        // Promoting a temporary workspace persists it across temporary workspace purges.
        assert!(
            db.set_workspace_temporary(&WorkspaceId::from("ws-temp-keep"), false, 500)
                .unwrap()
        );
        let purge = db.delete_temporary_workspaces().unwrap();
        assert_eq!(purge.workspace_ids, vec![WorkspaceId::from("ws-temp-drop")]);
        assert_eq!(purge.chat_ids, vec![ChatId::from("chat-drop")]);
        assert_eq!(purge.terminal_ids, vec![TerminalId::from("term-drop")]);

        let remaining_ws: Vec<String> = db
            .read()
            .list_workspaces()
            .unwrap()
            .into_iter()
            .map(|ws| ws.id.to_string())
            .collect();

        assert_eq!(remaining_ws, vec!["ws-perm", "ws-temp-keep"]);
        assert!(
            !db.read()
                .get_workspace(&WorkspaceId::from("ws-temp-keep"))
                .unwrap()
                .unwrap()
                .temporary
        );
        assert!(
            db.read()
                .get_chat(&ChatId::from("chat-keep"))
                .unwrap()
                .is_some()
        );
        assert!(
            db.read()
                .get_chat(&ChatId::from("chat-drop"))
                .unwrap()
                .is_none()
        );
        assert!(db.read().list_terminals().unwrap().is_empty());

        Ok(())
    })
    .unwrap();
}

#[test]
fn pinned_workspaces_and_chats_persist_and_archive_clears_pin() {
    let _ = Database::open_in_memory_and_hydrate(|db| {
        let ws_a = make_workspace("ws-a", "/repo/a", None);
        let ws_b = make_workspace("ws-b", "/repo/b", None);
        let ws_c = make_workspace("ws-c", "/repo/c", None);
        db.upsert_workspace(&ws_a, Some(0)).unwrap();
        db.upsert_workspace(&ws_b, Some(1)).unwrap();
        db.upsert_workspace(&ws_c, Some(2)).unwrap();
        assert!(db.set_workspace_pinned(&ws_c.id, true, 300).unwrap());

        let listed_ws: Vec<(String, bool)> = db
            .read()
            .list_workspaces()
            .unwrap()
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

        let mut chat_1 = make_chat("chat-1", "ws-a", None);
        chat_1.tab_order = 0;
        let mut chat_2 = make_chat("chat-2", "ws-a", None);
        chat_2.tab_order = 1;
        db.upsert_chat(&chat_1).unwrap();
        db.upsert_chat(&chat_2).unwrap();

        assert!(
            db.set_chat_pinned(&chat_2.chat_id, true, 400)
                .unwrap()
                .expect("pinned chat")
                .pinned
        );

        let listed_chats: Vec<(String, bool)> = db
            .read()
            .list_chats(&ChatListFilter {
                workspace_id: Some(ws_a.id.clone()),
                ..ChatListFilter::default()
            })
            .unwrap()
            .into_iter()
            .map(|chat| (chat.chat_id.to_string(), chat.pinned))
            .collect();

        assert_eq!(
            listed_chats,
            vec![("chat-2".to_string(), true), ("chat-1".to_string(), false)]
        );

        // Archiving a pinned chat clears its pinned state.
        let archived = db
            .archive_chat(&chat_2.chat_id, 500)
            .unwrap()
            .expect("archived chat");
        assert_eq!(archived.lifecycle, ChatLifecycle::Archived);
        assert!(!archived.pinned);

        Ok(())
    })
    .unwrap();
}

#[test]
fn migrates_v9_to_v10_and_backfills_chat_last_activity_at_ms() {
    use nmd_protocol::chat::{
        ChatBackendMeta, ExternalImportMeta, TranscriptItem, UserMessageItem,
    };
    use nmd_protocol::workspace::ExternalChatSource;

    let dir = tempdir().expect("temp dir");
    let db_path = dir.path().join("migrate-v9-to-v10.sqlite3");

    {
        let (db, ()) = Database::open_and_hydrate(&db_path, |db| {
            let ws = make_workspace("ws-v10", "/repo-v10", None);
            db.upsert_workspace(&ws, None)?;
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
                &[TranscriptItem::UserMessage(Box::new(UserMessageItem {
                    id: TranscriptItemId::from("u-v10-1"),
                    turn: 1,
                    text: "Persisted message".to_string(),
                    attachments: Vec::new(),
                    references: None,
                    created_at_ms: 7_500,
                }))],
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
        })
        .unwrap();
        drop(db);

        // Simulate a v9 database without chats.last_activity_at_ms.
        let raw = Connection::open(&db_path).unwrap();
        raw.execute_batch(
            "ALTER TABLE chats DROP COLUMN last_activity_at_ms; PRAGMA user_version = 9;",
        )
        .unwrap();
    }

    let _ = Database::open_and_hydrate(&db_path, |db| {
        assert_eq!(db.read().schema_version().unwrap(), CURRENT_SCHEMA_VERSION);

        let empty = db
            .read()
            .get_chat(&ChatId::from("chat-empty"))
            .unwrap()
            .expect("empty chat exists");
        assert_eq!(empty.last_activity_at_ms, None);

        let active = db
            .read()
            .get_chat(&ChatId::from("chat-active"))
            .unwrap()
            .expect("active chat exists");
        assert_eq!(active.last_activity_at_ms, Some(7_500));

        let external = db
            .read()
            .get_chat(&ChatId::from("chat-external"))
            .unwrap()
            .expect("external chat exists");
        assert_eq!(external.last_activity_at_ms, Some(8_200));

        Ok(())
    })
    .unwrap();
}

#[test]
fn get_recent_user_prompts_dedups_consecutive_and_respects_limit() {
    let _ = Database::open_in_memory_and_hydrate(|db| {
        db.upsert_provider(&make_claude_provider("claude"), 1_000)?;
        db.upsert_workspace(&make_workspace("ws-1", "/repo", Some("claude")), None)?;
        db.upsert_chat(&make_chat("chat-1", "ws-1", Some("claude")))?;
        db.upsert_chat(&make_chat("chat-2", "ws-1", Some("claude")))?;

        let user = |id: &str, turn: u32, text: &str| {
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from(id),
                turn,
                text: text.to_string(),
                attachments: Vec::new(),
                references: None,
                created_at_ms: u64::from(turn) * 1000,
            }))
        };

        let assistant = |id: &str, turn: u32, text: &str| {
            TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                id: TranscriptItemId::from(id),
                turn,
                text: text.to_string(),
                images: None,
                async_questions: None,
                streaming: false,
                created_at_ms: u64::from(turn) * 1000 + 1,
            }))
        };

        db.append_transcript_items(
            &ChatId::from("chat-1"),
            0,
            &[
                user("u1", 1, "first prompt"),
                assistant("a1", 1, "reply 1"),
                user("u2", 2, "  second\nline two  "),
                user("u3", 3, "   "),
                user("u4", 4, "second\nline two"),
                user("u5", 5, "first prompt"),
                user("u6", 6, "latest prompt"),
                user("u7", 7, "latest prompt"),
            ],
        )?;

        db.append_transcript_items(&ChatId::from("chat-2"), 0, &[user("o1", 1, "other chat")])?;
        let all = db
            .read()
            .get_recent_user_prompts(&ChatId::from("chat-1"), 20)?;

        assert_eq!(
            all,
            vec![
                "first prompt".to_string(),
                "second\nline two".to_string(),
                "first prompt".to_string(),
                "latest prompt".to_string(),
            ]
        );

        let limited = db
            .read()
            .get_recent_user_prompts(&ChatId::from("chat-1"), 2)?;
        assert_eq!(
            limited,
            vec!["first prompt".to_string(), "latest prompt".to_string()]
        );

        assert!(
            db.read()
                .get_recent_user_prompts(&ChatId::from("chat-1"), 0)?
                .is_empty()
        );

        Ok(())
    })
    .unwrap();
}

#[test]
fn v11_to_v12_migration_adds_workspaces_removed_at_ms() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("migrate-v11-v12.sqlite");

    {
        let (db, ()) = Database::open_and_hydrate(&db_path, |db| {
            let ws = make_workspace("ws-v11", "/tmp/ws-v11", None);
            db.upsert_workspace(&ws, Some(0))?;
            Ok(())
        })
        .unwrap();
        drop(db);

        // Simulate a v11 database before workspaces.removed_at_ms existed.
        let raw = Connection::open(&db_path).unwrap();
        raw.execute_batch(
            "ALTER TABLE workspaces DROP COLUMN removed_at_ms; PRAGMA user_version = 11;",
        )
        .unwrap();
    }

    let _ = Database::open_and_hydrate(&db_path, |db| {
        assert_eq!(db.read().schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
        let workspaces = db.read().list_workspaces().unwrap();
        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0].id, WorkspaceId::from("ws-v11"));
        assert!(db.read().list_removed_workspaces().unwrap().is_empty());
        Ok(())
    })
    .unwrap();
}

#[test]
fn remove_workspace_keep_data_hides_and_restores_all_child_records() {
    use nmd_storage::records::{GlobalSearchQuery, GlobalSearchScope};

    let dir = tempdir().unwrap();
    let db_path = dir.path().join("keep-data-workspace.sqlite");
    let cipher = SecretCipher::new(&[0x5Au8; 32]);

    let _ = Database::open_and_hydrate(&db_path, |db| {
        let mut ws = make_workspace("ws-keep", "/tmp/keep-data-repo", Some("prov-1"));
        ws.name = "Keep Data Repo".to_string();
        let provider = make_claude_provider("prov-1");
        db.upsert_provider(&provider, 1_000)?;
        db.upsert_workspace(&ws, Some(0))?;
        let mut chat = make_chat("chat-keep", "ws-keep", Some("prov-1"));
        chat.title = "Preserved Conversation".to_string();
        db.upsert_chat(&chat)?;
        let blob_id = BlobId::from("a".repeat(64));

        db.append_transcript_items(
            &chat.chat_id,
            0,
            &[TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u-keep"),
                turn: 1,
                text: "unique_preserved_needle in workspace transcript".to_string(),
                attachments: vec![BlobRef {
                    blob_id: blob_id.clone(),
                    media_type: "image/png".to_string(),
                    byte_length: 128,
                }],
                references: None,
                created_at_ms: 1_000,
            }))],
        )?;

        db.set_draft(
            &chat.chat_id,
            &StoredComposerDraft {
                text: "unsent draft text".to_string(),
                ..StoredComposerDraft::default()
            },
            1_100,
        )?;

        db.upsert_terminal(&TerminalRecord {
            id: TerminalId::from("term-keep"),
            workspace_id: ws.id.clone(),
            placement: TerminalPlacement::WorkspaceTab,
            profile_id: Some(TerminalProfileId::from("default")),
            cwd: ws.root_path.clone(),
            shell: "pwsh".to_string(),
            title: "Shell".to_string(),
            custom_title: None,
            hibernated: false,
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        })?;

        db.upsert_mcp_server(
            &McpServerConfig {
                id: McpServerId::from("mcp-global"),
                name: "global-mcp".to_string(),
                scope: McpServerScope::Global,
                workspace_id: None,
                enabled: true,
                updated_at_ms: 1_000,
                transport: McpTransportConfig::Stdio {
                    command: "npx".to_string(),
                    args: vec![],
                    env: vec![],
                    share_via_http: false,
                },
            },
            &cipher,
        )?;

        db.upsert_mcp_server(
            &McpServerConfig {
                id: McpServerId::from("mcp-ws"),
                name: "workspace-mcp".to_string(),
                scope: McpServerScope::Workspace,
                workspace_id: Some(ws.id.clone()),
                enabled: true,
                updated_at_ms: 1_000,
                transport: McpTransportConfig::Stdio {
                    command: "node".to_string(),
                    args: vec![],
                    env: vec![],
                    share_via_http: false,
                },
            },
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
        assert_eq!(active_mcp[0].id, McpServerId::from("mcp-global"));
        let stats = db.read().get_storage_stats()?;
        assert_eq!(stats.workspace_count, 0);
        assert_eq!(stats.transcript_item_count, 1);

        // Blobs referenced by preserved transcripts stay protected from orphan GC.
        assert!(db.read().list_referenced_blob_ids()?.contains(&blob_id));

        let hidden_search = db.read().global_search(&GlobalSearchQuery {
            raw_query: "unique_preserved_needle".to_string(),
            scope: GlobalSearchScope::All,
            ..GlobalSearchQuery::default()
        })?;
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

        let restored_search = db.read().global_search(&GlobalSearchQuery {
            raw_query: "unique_preserved_needle".to_string(),
            scope: GlobalSearchScope::All,
            ..GlobalSearchQuery::default()
        })?;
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
