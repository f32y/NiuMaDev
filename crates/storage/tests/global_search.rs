use nmd_protocol::chat::{
    AssistantMessageItem, ToolCallItem, ToolCallKind, ToolCallStatus, TranscriptItem, TurnOutcome,
    TurnStatusItem, UserMessageItem,
};
use nmd_protocol::id::{ChatId, ExternalChatId, ToolCallId, TranscriptItemId, WorkspaceId};
use nmd_protocol::provider::ProviderKind;
use nmd_protocol::workspace::{ChatKind, ChatLifecycle, WorkspaceConfig};
use nmd_storage::database::SqliteDatabase;
use nmd_storage::database::search::{execute_global_search, open_readonly_search_connection};
use nmd_storage::records::{
    ChatDeleteOptions, ChatRecord, GlobalSearchQuery, GlobalSearchScope, SearchMatchSource,
};
use tempfile::TempDir;

fn make_workspace(id: &str, name: &str, path: &str, ts: u64) -> WorkspaceConfig {
    WorkspaceConfig {
        id: WorkspaceId::from(id),
        name: name.to_string(),
        root_path: path.to_string(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        temporary: false,
        created_at_ms: ts,
        updated_at_ms: ts,
    }
}

fn make_chat(
    chat_id: &str,
    workspace_id: &str,
    title: &str,
    lifecycle: ChatLifecycle,
    updated_at_ms: u64,
) -> ChatRecord {
    ChatRecord {
        chat_id: ChatId::from(chat_id),
        workspace_id: WorkspaceId::from(workspace_id),
        provider_id: None,
        provider_kind: ProviderKind::Claude,
        external_chat_id: ExternalChatId::from(format!("ext-{chat_id}")),
        cwd: "/tmp/repo".to_string(),
        title: title.to_string(),
        custom_title: None,
        lifecycle,
        hibernated: false,
        chat_kind: ChatKind::Main,
        parent_chat_id: None,
        forked_from_turn: None,
        forked_from_item_id: None,
        pending_handoff_text: None,
        tab_order: 0,
        last_mode_id: None,
        last_model_id: None,
        last_thought_level: None,
        usage: None,
        plan: Vec::new(),
        backend_meta: Default::default(),
        created_at_ms: updated_at_ms.saturating_sub(1000),
        updated_at_ms,
        archived_at_ms: (lifecycle == ChatLifecycle::Archived).then_some(updated_at_ms),
    }
}

fn user_msg(id: &str, turn: u32, text: &str, ts: u64) -> TranscriptItem {
    TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: TranscriptItemId::from(id),
        turn,
        text: text.to_string(),
        attachments: Vec::new(),
        references: None,
        created_at_ms: ts,
    }))
}

fn assistant_msg(id: &str, turn: u32, text: &str, ts: u64) -> TranscriptItem {
    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
        id: TranscriptItemId::from(id),
        turn,
        text: text.to_string(),
        images: None,
        streaming: false,
        created_at_ms: ts,
    }))
}

fn tool_call_msg(id: &str, turn: u32, title: &str, output: &str, ts: u64) -> TranscriptItem {
    TranscriptItem::ToolCall(Box::new(ToolCallItem {
        id: TranscriptItemId::from(id),
        turn,
        tool_call_id: ToolCallId::from(format!("tc-{id}")),
        name: "shell".to_string(),
        title: title.to_string(),
        tool_kind: ToolCallKind::Execute,
        status: ToolCallStatus::Completed,
        locations: Vec::new(),
        diffs: None,
        images: None,
        html_render: None,
        input_text: None,
        output_text: Some(output.to_string()),
        exit_code: Some(0),
        created_at_ms: ts,
    }))
}

fn empty_turn_status(id: &str, turn: u32, ts: u64) -> TranscriptItem {
    TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
        id: TranscriptItemId::from(id),
        turn,
        status: TurnOutcome::Completed,
        started_at_ms: ts,
        ended_at_ms: ts + 10,
        duration_ms: 10,
        plan: None,
        created_at_ms: ts,
    }))
}

#[test]
fn global_search_handles_substrings_cjk_short_queries_filters_and_ranking() {
    let db = SqliteDatabase::open_in_memory().expect("open in-memory db");

    let ws_main = make_workspace("ws-1", "NiuMaDev", "/tmp/workspace/NiuMaDev", 1_000);
    let ws_other = make_workspace("ws-2", "MobileKit", "/tmp/workspace/MobileKit", 1_000);

    db.upsert_workspace(&ws_main, None).unwrap();
    db.upsert_workspace(&ws_other, None).unwrap();

    let c1 = make_chat(
        "c1",
        "ws-1",
        "GPUI UI Code Review",
        ChatLifecycle::Open,
        5_000,
    );

    let c2 = make_chat(
        "c2",
        "ws-1",
        "iOS App 完成情况检查",
        ChatLifecycle::Archived,
        4_000,
    );

    let c3 = make_chat(
        "c3",
        "ws-2",
        "Rust Build Pipeline",
        ChatLifecycle::Closed,
        3_000,
    );

    db.upsert_chat(&c1).unwrap();
    db.upsert_chat(&c2).unwrap();
    db.upsert_chat(&c3).unwrap();

    db.append_transcript_items(
        &c1.chat_id,
        0,
        &[
            user_msg("u1", 1, "请检查 clippy 警告", 5_001),
            assistant_msg(
                "a1",
                1,
                "Waiting for R1 clippy and `nmd_app --tests` compile check to complete.",
                5_002,
            ),
            tool_call_msg(
                "t1",
                1,
                "cargo check",
                "hidden_tool_stdout_marker_xyz123",
                5_003,
            ),
        ],
    )
    .unwrap();

    db.append_transcript_items(
        &c2.chat_id,
        0,
        &[
            user_msg("u2", 1, "修复 macOS 测试编译警告", 4_001),
            assistant_msg(
                "a2",
                1,
                "UniFFI 核心 + 原生 SwiftUI 客户端 + TestFlight 打包脚本已完成。",
                4_002,
            ),
        ],
    )
    .unwrap();

    db.append_transcript_items(
        &c3.chat_id,
        0,
        &[assistant_msg(
            "a3",
            1,
            "All integration tests passed cleanly.",
            3_001,
        )],
    )
    .unwrap();

    // 1. Substring FTS5 trigram match ("test" matches "--tests", "TestFlight", "tests")
    let res = db
        .global_search(&GlobalSearchQuery {
            raw_query: "test".to_string(),
            ..Default::default()
        })
        .unwrap();

    assert_eq!(res.conversations.len(), 3);
    assert_eq!(res.conversations[0].chat_id, c1.chat_id);
    assert_eq!(res.conversations[1].chat_id, c2.chat_id);
    assert_eq!(res.conversations[2].chat_id, c3.chat_id);
    assert_eq!(res.conversations[1].lifecycle, ChatLifecycle::Archived);

    let snippet_c2 = res.conversations[1].snippet.as_ref().unwrap();

    assert!(!snippet_c2.match_ranges.is_empty());
    assert_eq!(&snippet_c2.text[snippet_c2.match_ranges[0].clone()], "Test");

    // 2. Short 2-char Chinese query ("修复") uses short-query fallback cleanly
    let res_zh2 = db
        .global_search(&GlobalSearchQuery {
            raw_query: "修复".to_string(),
            ..Default::default()
        })
        .unwrap();

    assert_eq!(res_zh2.conversations.len(), 1);
    assert_eq!(res_zh2.conversations[0].chat_id, c2.chat_id);
    assert_eq!(
        res_zh2.conversations[0].matched_item_id,
        Some(TranscriptItemId::from("u2"))
    );

    // 3. Mixed CJK + English multi-term query ("TestFlight 脚本")
    let res_mixed = db
        .global_search(&GlobalSearchQuery {
            raw_query: "TestFlight 脚本".to_string(),
            ..Default::default()
        })
        .unwrap();

    assert_eq!(res_mixed.conversations.len(), 1);
    assert_eq!(res_mixed.conversations[0].chat_id, c2.chat_id);

    // 4. Tier 1 tool output excluded by default, included when include_tool_outputs = true
    let res_no_tools = db
        .global_search(&GlobalSearchQuery {
            raw_query: "hidden_tool_stdout_marker_xyz123".to_string(),
            include_tool_outputs: false,
            ..Default::default()
        })
        .unwrap();

    assert!(res_no_tools.conversations.is_empty());

    let res_with_tools = db
        .global_search(&GlobalSearchQuery {
            raw_query: "hidden_tool_stdout_marker_xyz123".to_string(),
            include_tool_outputs: true,
            ..Default::default()
        })
        .unwrap();

    assert_eq!(res_with_tools.conversations.len(), 1);
    assert_eq!(res_with_tools.conversations[0].chat_id, c1.chat_id);

    // 5. Exclude archived + workspace filter
    let res_filtered = db
        .global_search(&GlobalSearchQuery {
            raw_query: "test".to_string(),
            workspace_id: Some(ws_main.id.clone()),
            include_archived: false,
            ..Default::default()
        })
        .unwrap();

    assert_eq!(res_filtered.conversations.len(), 1);
    assert_eq!(res_filtered.conversations[0].chat_id, c1.chat_id);

    // 6. Empty query returns recent conversations with fallback previews + All scope includes workspaces
    let res_empty = db
        .global_search(&GlobalSearchQuery {
            raw_query: String::new(),
            scope: GlobalSearchScope::All,
            ..Default::default()
        })
        .unwrap();

    assert_eq!(res_empty.conversations.len(), 3);
    assert_eq!(res_empty.workspaces.len(), 2);
    assert_eq!(
        res_empty.conversations[0].match_source,
        SearchMatchSource::Recent
    );
    assert!(res_empty.conversations[0].snippet.is_some());

    db.verify_search_index_integrity().unwrap();
}

#[test]
fn search_index_remains_consistent_across_mutations_fork_deletes_and_backfill() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("search_test.sqlite");
    let db = SqliteDatabase::open(&db_path).unwrap();

    let ws = make_workspace("ws-a", "Alpha", "/tmp/alpha", 1_000);

    db.upsert_workspace(&ws, None).unwrap();

    let c1 = make_chat("chat-1", "ws-a", "Original", ChatLifecycle::Open, 2_000);

    db.upsert_chat(&c1).unwrap();

    db.append_transcript_items(
        &c1.chat_id,
        0,
        &[
            user_msg("m0", 1, "alpha_unique_token_111", 2_001),
            assistant_msg("m1", 1, "beta_unique_token_222", 2_002),
            empty_turn_status("s1", 1, 2_003),
        ],
    )
    .unwrap();

    // Fork chat and verify search docs copied
    let forked = make_chat("chat-fork", "ws-a", "Forked", ChatLifecycle::Open, 3_000);

    db.fork_chat_record(&forked, &c1.chat_id, 1).unwrap();
    db.verify_search_index_integrity().unwrap();

    let hits = db
        .global_search(&GlobalSearchQuery {
            raw_query: "beta_unique_token_222".to_string(),
            ..Default::default()
        })
        .unwrap();

    assert_eq!(hits.conversations.len(), 2);

    // Verify independent WAL read-only connection sees indexed results
    let ro_conn = open_readonly_search_connection(&db_path).unwrap();

    let ro_hits = execute_global_search(
        &ro_conn,
        &GlobalSearchQuery {
            raw_query: "alpha_unique_token_111".to_string(),
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(ro_hits.conversations.len(), 2);

    drop(ro_conn);

    // Truncate original chat from seq 1 -> beta token should only remain on fork
    db.truncate_transcript_from_seq(&c1.chat_id, 1).unwrap();
    db.verify_search_index_integrity().unwrap();

    let hits_after_trunc = db
        .global_search(&GlobalSearchQuery {
            raw_query: "beta_unique_token_222".to_string(),
            ..Default::default()
        })
        .unwrap();

    assert_eq!(hits_after_trunc.conversations.len(), 1);
    assert_eq!(hits_after_trunc.conversations[0].chat_id, forked.chat_id);

    // Delete forked chat -> FTS5 integrity must remain intact
    db.delete_chat(&forked.chat_id, &ChatDeleteOptions::default())
        .unwrap();

    db.verify_search_index_integrity().unwrap();

    // Simulate legacy upgrade backfill by clearing search docs & resetting backfill marker
    db.connection()
        .execute("DELETE FROM transcript_search_docs", [])
        .unwrap();

    db.connection()
        .execute(
            "INSERT INTO app_state (key, value_json, updated_at_ms)
             VALUES ('search_index_backfill_v1', 'false', 0)
             ON CONFLICT(key) DO UPDATE SET value_json = 'false'",
            [],
        )
        .unwrap();

    assert!(db.is_search_index_backfill_pending().unwrap());

    // Run incremental batches of 1 row (including empty_turn_status) and verify termination
    let mut loops = 0;

    loop {
        loops += 1;

        assert!(loops < 20, "backfill must terminate without looping");

        let progress = db.backfill_search_index_batch(1).unwrap();

        if progress.done {
            break;
        }
    }

    assert!(!db.is_search_index_backfill_pending().unwrap());

    db.verify_search_index_integrity().unwrap();

    let hits_after_backfill = db
        .global_search(&GlobalSearchQuery {
            raw_query: "alpha_unique_token_111".to_string(),
            ..Default::default()
        })
        .unwrap();

    assert_eq!(hits_after_backfill.conversations.len(), 1);
    assert_eq!(hits_after_backfill.conversations[0].chat_id, c1.chat_id);

    // Delete entire workspace -> FTS5 integrity must remain intact
    db.delete_workspace(&ws.id).unwrap();
    db.verify_search_index_integrity().unwrap();
}

#[test]
fn find_earlier_in_chat_counts_matches_and_returns_latest_seq() {
    let db = SqliteDatabase::open_in_memory().unwrap();

    let ws = make_workspace("ws-find", "Demo", "/tmp/demo", 1_000);

    db.upsert_workspace(&ws, None).unwrap();

    let chat = make_chat(
        "chat-find",
        "ws-find",
        "Long Chat",
        ChatLifecycle::Open,
        2_000,
    );

    db.upsert_chat(&chat).unwrap();

    db.append_transcript_items(
        &chat.chat_id,
        0,
        &[
            user_msg("u0", 1, "Alpha alpha first", 2_001),
            assistant_msg("a1", 1, "Unrelated middle reply", 2_002),
            assistant_msg("a2", 2, "Second ALPHA mention", 2_003),
            assistant_msg("a3", 3, "Loaded tail alpha", 2_004),
        ],
    )
    .unwrap();

    let insensitive = db
        .find_earlier_in_chat(&chat.chat_id, 3, "alpha", false)
        .unwrap();

    assert_eq!(insensitive.match_count, 3);
    assert_eq!(insensitive.latest_matching_seq, Some(2));

    let sensitive = db
        .find_earlier_in_chat(&chat.chat_id, 3, "Alpha", true)
        .unwrap();

    assert_eq!(sensitive.match_count, 1);
    assert_eq!(sensitive.latest_matching_seq, Some(0));
}
