use std::collections::HashSet;

use nmd_base::id::{BlobId, ChatId, SubagentId};
use nmd_chat_core::{
    InitialTranscriptWindow, PersistencePlan, PersistenceTracker, TranscriptStreamKey,
    TranscriptWindow,
};
use nmd_protocol::chat::{SubagentStatus, SubagentSummary, ViewSlots};
use nmd_storage::{Database, TranscriptStorageTarget};
use rusqlite::{Connection, params};
use tempfile::tempdir;

use super::sqlite_fixtures::{
    make_assistant_item, make_blob_ref, make_chat, make_user_item, make_workspace,
};

fn make_subagent_summary(id: &str, parent: Option<&str>) -> SubagentSummary {
    SubagentSummary {
        subagent_id: SubagentId::from(id),
        parent_subagent_id: parent.map(SubagentId::from),
        turn: 1,
        label: format!("Agent {id}"),
        agent_type: Some("research".to_string()),
        model: None,
        effort: None,
        status: SubagentStatus::Running,
        started_at_ms: 100,
        settled_at_ms: None,
        tokens: None,
        tool_count: None,
        current_operation: None,
        last_message: None,
        error: None,
        is_background: false,
        can_stop: true,
        has_transcript: true,
    }
}

#[test]
fn apply_persistence_plan_handles_main_and_subagent_streams_uniformly() {
    let _ = Database::open_in_memory_and_hydrate(|db| {
        db.upsert_workspace(&make_workspace("ws-plan", "/repo/plan", None), None)?;
        let chat = make_chat("chat-plan", "ws-plan", None);
        db.upsert_chat(&chat)?;

        let sub_id = SubagentId::from("sub-main");
        let child_id = SubagentId::from("sub-main:child");

        db.upsert_chat_subagent(
            &chat.chat_id,
            &make_subagent_summary("sub-main", None),
            Some(100),
        )?;

        db.upsert_chat_subagent(
            &chat.chat_id,
            &make_subagent_summary("sub-main:child", Some("sub-main")),
            Some(101),
        )?;

        let blob_main_0 = BlobId::from("1".repeat(64));
        let blob_main_1 = BlobId::from("2".repeat(64));
        let blob_sub_0 = BlobId::from("3".repeat(64));
        let blob_sub_1 = BlobId::from("4".repeat(64));
        let blob_child_0 = BlobId::from("5".repeat(64));

        let main_target = TranscriptStorageTarget::Main(&chat.chat_id);
        let sub_target = TranscriptStorageTarget::Subagent {
            chat_id: &chat.chat_id,
            subagent_id: &sub_id,
        };
        let child_target = TranscriptStorageTarget::Subagent {
            chat_id: &chat.chat_id,
            subagent_id: &child_id,
        };

        // NoChange leaves tables untouched.
        db.apply_persistence_plan(main_target, &PersistencePlan::NoChange)?;
        db.apply_persistence_plan(sub_target, &PersistencePlan::NoChange)?;

        assert_eq!(
            db.read()
                .load_transcript_page(main_target, None, 10)?
                .total_items,
            0
        );
        assert_eq!(
            db.read()
                .load_transcript_page(sub_target, None, 10)?
                .total_items,
            0
        );

        // FullReplace seeds main, parent subagent, and colon-prefixed child subagent.
        db.apply_persistence_plan(
            main_target,
            &PersistencePlan::FullReplace(vec![
                make_user_item(
                    "m0",
                    1,
                    "first",
                    vec![make_blob_ref(&blob_main_0, "image/png", 64)],
                    10,
                ),
                make_assistant_item(
                    "m1",
                    1,
                    "reply",
                    Some(vec![make_blob_ref(&blob_main_1, "image/png", 64)]),
                    true,
                    20,
                ),
            ]),
        )?;

        db.apply_persistence_plan(
            sub_target,
            &PersistencePlan::FullReplace(vec![
                make_user_item(
                    "s0",
                    1,
                    "sub-first",
                    vec![make_blob_ref(&blob_sub_0, "image/png", 64)],
                    10,
                ),
                make_assistant_item(
                    "s1",
                    1,
                    "sub-reply",
                    Some(vec![make_blob_ref(&blob_sub_1, "image/png", 64)]),
                    true,
                    20,
                ),
            ]),
        )?;

        db.apply_persistence_plan(
            child_target,
            &PersistencePlan::FullReplace(vec![make_user_item(
                "c0",
                1,
                "child-first",
                vec![make_blob_ref(&blob_child_0, "image/png", 64)],
                15,
            )]),
        )?;

        // Incremental delta on main truncates seq 1 (dropping blob_main_1) and upserts replacement.
        db.apply_persistence_plan(
            main_target,
            &PersistencePlan::Incremental {
                truncate_from_seq: Some(1),
                upserts: vec![(
                    1,
                    make_assistant_item("m1b", 1, "reply-v2", None, false, 25),
                )],
            },
        )?;

        let main_page = db.read().load_transcript_page(main_target, None, 10)?;
        assert_eq!(main_page.items.len(), 2);
        assert_eq!(main_page.items[1].id().as_str(), "m1b");

        // Incremental delta on sub-main truncates from seq 0 without affecting sub-main:child media refs.
        db.apply_persistence_plan(
            sub_target,
            &PersistencePlan::Incremental {
                truncate_from_seq: Some(0),
                upserts: vec![(0, make_user_item("s0b", 1, "sub-rewound", vec![], 30))],
            },
        )?;

        let sub_page = db.read().load_transcript_page(sub_target, None, 10)?;
        assert_eq!(sub_page.items.len(), 1);
        assert_eq!(sub_page.items[0].id().as_str(), "s0b");

        let refs = db.read().list_referenced_blob_ids()?;
        assert_eq!(refs, HashSet::from([blob_main_0, blob_child_0]));

        Ok(())
    })
    .unwrap();
}

#[test]
fn partial_window_subagent_delta_preserves_unloaded_prefix_rows() {
    let _ = Database::open_in_memory_and_hydrate(|db| {
        db.upsert_workspace(&make_workspace("ws-sub-win", "/repo/sub-win", None), None)?;
        let chat = make_chat("chat-sub-win", "ws-sub-win", None);
        db.upsert_chat(&chat)?;

        let sub_id = SubagentId::from("sub-partial");

        db.upsert_chat_subagent(
            &chat.chat_id,
            &make_subagent_summary("sub-partial", None),
            Some(100),
        )?;

        let blob_early = BlobId::from("a".repeat(64));
        let target = TranscriptStorageTarget::Subagent {
            chat_id: &chat.chat_id,
            subagent_id: &sub_id,
        };

        // Seed 5 persisted rows (seq 0..5).
        let seeded = vec![
            make_user_item(
                "s0",
                1,
                "zero",
                vec![make_blob_ref(&blob_early, "image/png", 32)],
                10,
            ),
            make_assistant_item("s1", 1, "one", None, false, 11),
            make_user_item("s2", 2, "two", vec![], 12),
            make_assistant_item("s3", 2, "three", None, false, 13),
            make_user_item("s4", 3, "four", vec![], 14),
        ];
        db.apply_persistence_plan(target, &PersistencePlan::FullReplace(seeded))?;

        // Hydrate only the tail 2 rows (first_seq = 3, total = 5) into TranscriptWindow.
        let tail = db.read().load_transcript_page(target, None, 2)?;
        assert_eq!(tail.first_seq, Some(3));
        assert_eq!(tail.last_seq, Some(4));
        assert!(tail.has_more_before);

        let mut window = TranscriptWindow::from_initial(
            TranscriptStreamKey::Subagent {
                chat_id: chat.chat_id.clone(),
                subagent_id: sub_id.clone(),
            },
            ViewSlots::default(),
            InitialTranscriptWindow::PersistedTail {
                first_seq: tail.cursor_start_index(),
                total_items: tail.total_items,
                items: tail.items,
            },
            false,
        );

        let mut tracker = PersistenceTracker::new_clean();

        // Push a new item at abs_seq 5 and force a rewrite of the loaded window.
        let seq5 = window.push_item(make_assistant_item("s5", 3, "five", None, false, 15));
        assert_eq!(seq5, 5);
        tracker.mark_upsert(seq5);
        tracker.mark_rewrite_loaded_window();

        let plan = tracker.take_plan(&window);

        assert!(matches!(
            plan,
            PersistencePlan::Incremental {
                truncate_from_seq: Some(3),
                ..
            }
        ));

        db.apply_persistence_plan(target, &plan)?;

        // Older rows 0..3 and blob_early must remain untouched in SQLite.
        let full = db.read().load_transcript_page(target, None, 10)?;
        let ids: Vec<&str> = full.items.iter().map(|item| item.id().as_str()).collect();
        assert_eq!(ids, vec!["s0", "s1", "s2", "s3", "s4", "s5"]);
        assert!(db.read().list_referenced_blob_ids()?.contains(&blob_early));

        Ok(())
    })
    .unwrap();
}

#[tokio::test]
async fn async_database_helpers_and_find_first_seq_for_turn_roundtrip() {
    let db = Database::open_in_memory().expect("in-memory db");
    let chat = make_chat("chat-async", "ws-async", None);
    let chat_id = chat.chat_id.clone();

    db.write(move |tx| {
        tx.upsert_workspace(&make_workspace("ws-async", "/repo/async", None), None)?;
        tx.upsert_chat(&chat)?;
        Ok(())
    })
    .await
    .unwrap();

    assert_eq!(db.find_first_seq_for_turn(&chat_id, 1).await.unwrap(), None);

    let items = vec![
        make_user_item("u1", 1, "turn 1", vec![], 10),
        make_assistant_item("a1", 1, "reply 1", None, false, 11),
        make_user_item("u3", 3, "turn 3", vec![], 30),
        make_assistant_item("a3", 3, "reply 3", None, false, 31),
        make_user_item("u5", 5, "turn 5", vec![], 50),
    ];

    let target = TranscriptStorageTarget::Main(&chat_id);
    db.apply_persistence_plan(target, &PersistencePlan::FullReplace(items))
        .await
        .unwrap();

    assert_eq!(
        db.find_first_seq_for_turn(&chat_id, 1).await.unwrap(),
        Some(0)
    );
    assert_eq!(
        db.find_first_seq_for_turn(&chat_id, 2).await.unwrap(),
        Some(2)
    );
    assert_eq!(
        db.find_first_seq_for_turn(&chat_id, 3).await.unwrap(),
        Some(2)
    );
    assert_eq!(
        db.find_first_seq_for_turn(&chat_id, 5).await.unwrap(),
        Some(4)
    );
    assert_eq!(db.find_first_seq_for_turn(&chat_id, 6).await.unwrap(), None);

    let tail = db.load_transcript_page(target, None, 2).await.unwrap();
    assert_eq!(tail.first_seq, Some(3));
    assert_eq!(tail.last_seq, Some(4));
    assert_eq!(tail.next_seq(), 5);
    assert!(tail.has_more_before);

    let older = db
        .load_transcript_page(target, tail.first_seq, 2)
        .await
        .unwrap();
    assert_eq!(older.first_seq, Some(1));
    assert_eq!(older.last_seq, Some(2));
    assert!(older.has_more_before);

    db.shutdown().await;
}

#[test]
fn build_keyset_page_skips_corrupt_json_rows_accurately_for_main_and_subagent() {
    let dir = tempdir().expect("temp dir");
    let db_path = dir.path().join("corrupt_pages.sqlite");
    let chat_id = ChatId::from("chat-corrupt");
    let sub_id = SubagentId::from("sub-corrupt");
    let chat_tail_corrupt = ChatId::from("chat-tail-corrupt");
    let chat_head_corrupt = ChatId::from("chat-head-corrupt");
    let chat_all_corrupt = ChatId::from("chat-all-corrupt");

    {
        let (db, ()) = Database::open_and_hydrate(&db_path, |tx| {
            tx.upsert_workspace(&make_workspace("ws-c", "/repo/c", None), None)?;
            tx.upsert_chat(&make_chat("chat-corrupt", "ws-c", None))?;
            tx.upsert_chat(&make_chat("chat-tail-corrupt", "ws-c", None))?;
            tx.upsert_chat(&make_chat("chat-head-corrupt", "ws-c", None))?;
            tx.upsert_chat(&make_chat("chat-all-corrupt", "ws-c", None))?;

            tx.upsert_chat_subagent(
                &chat_id,
                &make_subagent_summary("sub-corrupt", None),
                Some(100),
            )?;

            let five = vec![
                make_user_item("m0", 1, "zero", vec![], 10),
                make_assistant_item("m1", 1, "one", None, false, 11),
                make_user_item("m2", 2, "two", vec![], 12),
                make_assistant_item("m3", 2, "three", None, false, 13),
                make_user_item("m4", 3, "four", vec![], 14),
            ];
            tx.replace_transcript(&chat_id, &five)?;
            tx.replace_subagent_transcript(&chat_id, &sub_id, &five)?;

            let three = vec![
                make_user_item("t0", 1, "zero", vec![], 10),
                make_assistant_item("t1", 1, "one", None, false, 11),
                make_user_item("t2", 2, "two", vec![], 12),
            ];
            tx.replace_transcript(&chat_tail_corrupt, &three)?;
            tx.replace_transcript(&chat_head_corrupt, &three)?;
            tx.replace_transcript(&chat_all_corrupt, &three[..2])?;

            Ok(())
        })
        .unwrap();
        drop(db);
    }

    // Corrupt specific payload_json rows directly in SQLite.
    {
        let raw = Connection::open(&db_path).expect("open raw sqlite");

        raw.execute(
            "UPDATE transcript_items SET payload_json = '{bad' WHERE chat_id = ?1 AND seq = 2",
            params![chat_id.as_str()],
        )
        .unwrap();

        raw.execute(
            "UPDATE subagent_transcript_items SET payload_json = '{bad'
             WHERE chat_id = ?1 AND subagent_id = ?2 AND seq = 2",
            params![chat_id.as_str(), sub_id.as_str()],
        )
        .unwrap();

        raw.execute(
            "UPDATE transcript_items SET payload_json = '{bad' WHERE chat_id = ?1 AND seq = 2",
            params![chat_tail_corrupt.as_str()],
        )
        .unwrap();

        raw.execute(
            "UPDATE transcript_items SET payload_json = '{bad' WHERE chat_id = ?1 AND seq = 0",
            params![chat_head_corrupt.as_str()],
        )
        .unwrap();

        raw.execute(
            "UPDATE transcript_items SET payload_json = '{bad' WHERE chat_id = ?1",
            params![chat_all_corrupt.as_str()],
        )
        .unwrap();
    }

    let _ = Database::open_and_hydrate(&db_path, |tx| {
        let reader = tx.read();

        // 1. Middle corrupt row (seq = 2) on both main and subagent streams.
        for target in [
            TranscriptStorageTarget::Main(&chat_id),
            TranscriptStorageTarget::Subagent {
                chat_id: &chat_id,
                subagent_id: &sub_id,
            },
        ] {
            let p1 = reader.load_transcript_page(target, None, 2)?;
            assert_eq!(
                p1.items.iter().map(|i| i.id().as_str()).collect::<Vec<_>>(),
                vec!["m3", "m4"]
            );
            assert_eq!(p1.first_seq, Some(3));
            assert_eq!(p1.last_seq, Some(4));
            assert_eq!(p1.next_seq(), 5);
            assert!(p1.has_more_before);
            assert_eq!(p1.total_items, 4);

            // Stepping backwards with page_size = 1 must skip seq 2 cleanly and reach seq 1 then 0.
            let p2 = reader.load_transcript_page(target, p1.first_seq, 1)?;
            assert_eq!(
                p2.items.iter().map(|i| i.id().as_str()).collect::<Vec<_>>(),
                vec!["m1"]
            );
            assert_eq!(p2.first_seq, Some(1));
            assert_eq!(p2.last_seq, Some(1));
            assert!(p2.has_more_before);

            let p3 = reader.load_transcript_page(target, p2.first_seq, 1)?;
            assert_eq!(
                p3.items.iter().map(|i| i.id().as_str()).collect::<Vec<_>>(),
                vec!["m0"]
            );
            assert_eq!(p3.first_seq, Some(0));
            assert_eq!(p3.last_seq, Some(0));
            assert!(!p3.has_more_before);
        }

        // 2. Corrupt tail row (seq = 2) derives last_seq = Some(1) and has_more_before = false.
        let tail_corrupt = reader.get_transcript_tail(&chat_tail_corrupt, 2)?;

        assert_eq!(
            tail_corrupt
                .items
                .iter()
                .map(|i| i.id().as_str())
                .collect::<Vec<_>>(),
            vec!["t0", "t1"]
        );
        assert_eq!(tail_corrupt.first_seq, Some(0));
        assert_eq!(tail_corrupt.last_seq, Some(1));
        assert_eq!(tail_corrupt.next_seq(), 2);
        assert!(!tail_corrupt.has_more_before);
        assert_eq!(tail_corrupt.total_items, 2);

        // 3. Corrupt head row (seq = 0) reports has_more_before = false so pagination terminates.
        let head_corrupt = reader.get_transcript_tail(&chat_head_corrupt, 2)?;

        assert_eq!(
            head_corrupt
                .items
                .iter()
                .map(|i| i.id().as_str())
                .collect::<Vec<_>>(),
            vec!["t1", "t2"]
        );
        assert_eq!(head_corrupt.first_seq, Some(1));
        assert_eq!(head_corrupt.last_seq, Some(2));
        assert_eq!(head_corrupt.next_seq(), 3);
        assert!(!head_corrupt.has_more_before);
        assert_eq!(head_corrupt.cursor_start_index(), 0);
        assert_eq!(head_corrupt.total_items, 2);

        // 4. All corrupt rows produce an empty page with None bounds and total_items = 0.
        let all_corrupt = reader.get_transcript_tail(&chat_all_corrupt, 2)?;
        assert!(all_corrupt.items.is_empty());
        assert_eq!(all_corrupt.first_seq, None);
        assert_eq!(all_corrupt.last_seq, None);
        assert_eq!(all_corrupt.next_seq(), 0);
        assert!(!all_corrupt.has_more_before);
        assert_eq!(all_corrupt.total_items, 0);

        Ok(())
    })
    .unwrap();
}
