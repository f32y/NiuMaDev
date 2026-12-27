use nmd_base::id::{BotId, ChatId, ToolCallId, TranscriptItemId};
use nmd_protocol::chat::{
    PrecomputedToolDiff, SubagentItem, SubagentStatus, SubagentSummary, ToolCallItem,
    ToolCallStatus, ToolCallType, ToolDiff, ToolDiffChangeType, TranscriptItem, TurnOutcome,
};
use nmd_protocol::chat_recap::{ChatRecapQuery, RecapBucketRange, RecapGranularity};
use nmd_protocol::fixtures::{assistant_msg_at, thought_msg_at, turn_status_span, user_msg_at};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::{ChatLifecycle, WorkspaceType};
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::{ChatRecord, WorkspaceConfig};
use nmd_storage::{CURRENT_SCHEMA_VERSION, Database};
use rusqlite::{Connection, params};
use tempfile::TempDir;

use super::sqlite_fixtures::make_subagent_summary;

const DAY_MS: u64 = 24 * 60 * 60 * 1_000;
const BASE_DAY_MS: u64 = 1_766_534_400_000; // 2025-12-24 00:00:00 UTC

fn recap_workspace(
    id: &str,
    name: &str,
    path: &str,
    workspace_type: WorkspaceType,
) -> WorkspaceConfig {
    WorkspaceConfig {
        workspace_type,
        bot_id: (workspace_type == WorkspaceType::BotHome)
            .then(|| BotId::from(format!("bot-{id}"))),
        created_at_ms: BASE_DAY_MS,
        updated_at_ms: BASE_DAY_MS,
        ..WorkspaceConfig::test(id, name, path)
    }
}

#[allow(clippy::too_many_arguments)]
fn recap_chat(
    chat_id: &str,
    workspace_id: &str,
    provider_id: Option<&str>,
    provider_type: ProviderType,
    title: &str,
    lifecycle: ChatLifecycle,
    model_id: Option<&str>,
    created_at_ms: u64,
) -> ChatRecord {
    ChatRecord {
        provider_type,
        title: title.to_string(),
        lifecycle,
        last_model_id: model_id.map(ToString::to_string),
        created_at_ms,
        updated_at_ms: created_at_ms + 1_000,
        last_activity_at_ms: Some(created_at_ms + 1_000),
        archived_at_ms: (lifecycle == ChatLifecycle::Archived).then_some(created_at_ms + 1_000),
        ..ChatRecord::test(chat_id, workspace_id, provider_id, "/tmp/repo")
    }
}

fn tool_item(
    id: &str,
    turn: u32,
    name: &str,
    tool_type: ToolCallType,
    status: ToolCallStatus,
    diff: Option<(u32, u32)>,
    ts: u64,
) -> TranscriptItem {
    TranscriptItem::ToolCall(Box::new(ToolCallItem {
        id: TranscriptItemId::from(id),
        turn,
        tool_call_id: ToolCallId::from(format!("call-{id}")),
        name: name.to_string(),
        title: name.to_string(),
        tool_type,
        status,
        locations: Vec::new(),
        diffs: diff.map(|(added, deleted)| {
            vec![ToolDiff {
                path: "src/lib.rs".to_string(),
                old_text: None,
                new_text: String::new(),
                change_type: Some(ToolDiffChangeType::Edited),
                truncated: None,
                precomputed: Some(PrecomputedToolDiff {
                    added,
                    deleted,
                    content_hash: 42,
                    hunks: Vec::new(),
                }),
            }]
        }),
        images: None,
        html_render: None,
        input_text: None,
        output_text: None,
        exit_code: None,
        input_summary: None,
        local_image_paths: None,
        mcp_target: None,
        is_internal_progress: false,
        focus_label: None,
        created_at_ms: ts,
    }))
}

fn week_buckets(start_ms: u64) -> Vec<RecapBucketRange> {
    (0..7)
        .map(|day| RecapBucketRange {
            key: format!("day-{day}"),
            label: format!("D{day}"),
            start_ms: start_ms + day * DAY_MS,
            end_ms: start_ms + (day + 1) * DAY_MS,
        })
        .collect()
}

fn day_recap_query() -> ChatRecapQuery {
    ChatRecapQuery {
        granularity: RecapGranularity::Day,
        start_ms: BASE_DAY_MS,
        end_ms: BASE_DAY_MS + DAY_MS,
        prev_start_ms: BASE_DAY_MS - DAY_MS,
        prev_end_ms: BASE_DAY_MS,
        buckets: vec![RecapBucketRange {
            key: "00".to_string(),
            label: "00:00".to_string(),
            start_ms: BASE_DAY_MS,
            end_ms: BASE_DAY_MS + DAY_MS,
        }],
        harness_filter: None,
        workspace_id: None,
        include_bots: false,
        top_sessions_limit: 10,
    }
}

#[tokio::test]
async fn aggregates_core_metrics_deltas_harnesses_bots_and_cache_preservation() {
    let db = Database::open_in_memory().expect("open in-memory db");

    db.write(|tx| {
        tx.upsert_provider(
            &ProviderConfig::test("p-claude", "Claude Code", ProviderType::Claude),
            0,
        )?;
        tx.upsert_provider(
            &ProviderConfig::test("p-codex", "Codex", ProviderType::Codex),
            1,
        )?;

        tx.upsert_workspace(
            &recap_workspace("ws-alpha", "Alpha", "/repo/alpha", WorkspaceType::Standard),
            None,
        )?;
        tx.upsert_workspace(
            &recap_workspace("ws-beta", "Beta", "/repo/beta", WorkspaceType::Standard),
            None,
        )?;
        tx.upsert_workspace(
            &recap_workspace("ws-bot", "Bot Home", "/repo/bot", WorkspaceType::BotHome),
            None,
        )?;

        // Previous week activity on chat-prev (closed, created before current week).
        let prev_ts = BASE_DAY_MS - 2 * DAY_MS + 1_000;

        tx.upsert_chat(&recap_chat(
            "chat-prev",
            "ws-alpha",
            Some("p-claude"),
            ProviderType::Claude,
            "Old refactor",
            ChatLifecycle::Closed,
            Some("claude-sonnet-4-5"),
            prev_ts,
        ))?;

        tx.append_transcript_items(
            &ChatId::from("chat-prev"),
            0,
            &[
                user_msg_at("p-u1", 1, "hello", prev_ts + 10),
                assistant_msg_at("p-a1", 1, "world12345", false, prev_ts + 20),
                tool_item(
                    "p-t1",
                    1,
                    "read_file",
                    ToolCallType::Read,
                    ToolCallStatus::Completed,
                    None,
                    prev_ts + 30,
                ),
            ],
        )?;

        // Current week: Day 0 + Day 1 activity on chat-1 (Claude, archived), Day 1 on chat-2 (Codex, open).
        let day0 = BASE_DAY_MS + 10_000;
        let day1 = BASE_DAY_MS + DAY_MS + 10_000;

        tx.upsert_chat(&recap_chat(
            "chat-1",
            "ws-alpha",
            Some("p-claude"),
            ProviderType::Claude,
            "Build Chat Recap",
            ChatLifecycle::Archived,
            Some("claude-opus-4-6"),
            day0,
        ))?;

        tx.append_transcript_items(
            &ChatId::from("chat-1"),
            0,
            &[
                user_msg_at("c1-u1", 1, "你好世界", day0 + 100), // 4 chars
                thought_msg_at("c1-th1", 1, "深度思考过程", false, day0 + 200), // 6 chars (separate from output)
                tool_item(
                    "c1-tc1",
                    1,
                    "edit_file",
                    ToolCallType::Edit,
                    ToolCallStatus::Completed,
                    Some((20, 5)),
                    day0 + 300,
                ),
                tool_item(
                    "c1-tc2",
                    1,
                    "bash",
                    ToolCallType::Execute,
                    ToolCallStatus::Failed,
                    None,
                    day0 + 400,
                ),
                assistant_msg_at("c1-a1", 1, "已经完成修改", false, day0 + 500), // 6 chars
                turn_status_span(
                    "c1-ts1",
                    1,
                    TurnOutcome::Completed,
                    day0 + 600 - 4_000,
                    day0 + 600,
                    None,
                ),
                user_msg_at("c1-u2", 2, "继续优化", day1 + 100), // 4 chars
                assistant_msg_at("c1-a2", 2, "优化完毕!", false, day1 + 200), // 5 chars
                turn_status_span(
                    "c1-ts2",
                    2,
                    TurnOutcome::Completed,
                    day1 + 300 - 10_000,
                    day1 + 300,
                    None,
                ),
                TranscriptItem::Subagent(Box::new(SubagentItem {
                    id: TranscriptItemId::from("c1-sub1"),
                    summary: SubagentSummary {
                        turn: 2,
                        label: "Code reviewer".to_string(),
                        status: SubagentStatus::Completed,
                        started_at_ms: day1 + 120,
                        settled_at_ms: Some(day1 + 180),
                        tool_count: Some(4),
                        can_stop: false,
                        ..make_subagent_summary("sa-1", None)
                    },
                    created_at_ms: day1 + 120,
                })),
            ],
        )?;

        tx.upsert_chat(&recap_chat(
            "chat-2",
            "ws-beta",
            Some("p-codex"),
            ProviderType::Codex,
            "Fix tests",
            ChatLifecycle::Open,
            Some("gpt-5.3-codex"),
            BASE_DAY_MS - 5 * DAY_MS, // created earlier, active in current week -> active but NOT new
        ))?;

        tx.append_transcript_items(
            &ChatId::from("chat-2"),
            0,
            &[
                user_msg_at("c2-u1", 1, "run tests", day1 + 500), // 9 chars
                tool_item(
                    "c2-tc1",
                    1,
                    "shell",
                    ToolCallType::Execute,
                    ToolCallStatus::Completed,
                    None,
                    day1 + 600,
                ),
                assistant_msg_at("c2-a1", 1, "all green", false, day1 + 700), // 9 chars
            ],
        )?;

        // Bot home chat (should be excluded by default, included when include_bots = true).
        tx.upsert_chat(&recap_chat(
            "chat-bot",
            "ws-bot",
            Some("p-claude"),
            ProviderType::Claude,
            "Nightly digest",
            ChatLifecycle::Open,
            Some("claude-sonnet-4-5"),
            day0,
        ))?;

        tx.append_transcript_items(
            &ChatId::from("chat-bot"),
            0,
            &[
                user_msg_at("b-u1", 1, "bot prompt", day0 + 700),
                assistant_msg_at("b-a1", 1, "bot reply", false, day0 + 800),
            ],
        )?;

        Ok(())
    })
    .await
    .expect("seed db");

    let query = ChatRecapQuery {
        granularity: RecapGranularity::Week,
        start_ms: BASE_DAY_MS,
        end_ms: BASE_DAY_MS + 7 * DAY_MS,
        prev_start_ms: BASE_DAY_MS - 7 * DAY_MS,
        prev_end_ms: BASE_DAY_MS,
        buckets: week_buckets(BASE_DAY_MS),
        harness_filter: None,
        workspace_id: None,
        include_bots: false,
        top_sessions_limit: 10,
    };
    let q_clone = query.clone();
    let snap = db
        .read(move |rx| rx.query_chat_recap(&q_clone))
        .await
        .expect("query recap");

    assert!(snap.backfill.done);
    assert_eq!(snap.summary.prompt_count, 3);
    assert_eq!(snap.summary.tool_call_count, 3);
    assert_eq!(snap.summary.subagent_count, 1);
    assert_eq!(snap.summary.subagent_tool_call_count, 4);
    assert_eq!(snap.summary.active_session_count, 2);
    assert_eq!(snap.summary.new_session_count, 1); // chat-1 created this week, chat-2 earlier
    assert_eq!(snap.summary.input_chars, 17); // 4 + 4 + 9
    assert_eq!(snap.summary.output_chars, 20); // 6 + 5 + 9 (excludes 6 thought chars!)
    assert_eq!(snap.summary.thought_chars, 6);
    assert_eq!(snap.summary.diff_added_lines, 20);
    assert_eq!(snap.summary.diff_deleted_lines, 5);
    assert_eq!(snap.summary.tool_completed_count, 2);
    assert_eq!(snap.summary.tool_failed_count, 1);
    assert_eq!(snap.summary.median_turn_duration_ms, Some(7_000));
    assert_eq!(snap.active_days, 2);
    assert_eq!(snap.longest_streak_days, 2);

    // Previous period delta baseline.
    assert_eq!(snap.previous.prompt_count, 1);
    assert_eq!(snap.previous.tool_call_count, 1);
    assert_eq!(snap.previous.active_session_count, 1);

    // Top harness is Claude Code (2 prompts vs Codex 1 prompt).
    assert_eq!(snap.top_harness().unwrap().name, "Claude Code");
    assert_eq!(snap.harnesses.len(), 2);

    // Including bots picks up chat-bot.
    let mut bot_query = query.clone();
    bot_query.include_bots = true;
    let bot_snap = db
        .read(move |rx| rx.query_chat_recap(&bot_query))
        .await
        .expect("query with bots");
    assert_eq!(bot_snap.summary.prompt_count, 4);
    assert_eq!(bot_snap.summary.active_session_count, 3);

    // Clearing transcript cache MUST preserve historical recap stats.
    db.write(|tx| tx.clear_transcript_cache())
        .await
        .expect("clear transcript cache");
    let q_after_clear = query.clone();
    let after_clear = db
        .read(move |rx| rx.query_chat_recap(&q_after_clear))
        .await
        .expect("query after cache clear");
    assert_eq!(after_clear.summary.prompt_count, 3);
    assert_eq!(after_clear.summary.output_chars, 20);
    assert_eq!(after_clear.summary.tool_call_count, 3);
}

#[tokio::test]
async fn fork_deduplicates_inherited_prefix_and_rewind_removes_truncated_rows() {
    let db = Database::open_in_memory().expect("open in-memory db");

    db.write(|tx| {
        tx.upsert_workspace(
            &recap_workspace("ws-1", "Repo", "/repo", WorkspaceType::Standard),
            None,
        )?;

        let parent = recap_chat(
            "chat-parent",
            "ws-1",
            None,
            ProviderType::Antigravity,
            "Parent",
            ChatLifecycle::Open,
            Some("gemini-2.5-pro"),
            BASE_DAY_MS,
        );
        tx.upsert_chat(&parent)?;

        tx.append_transcript_items(
            &ChatId::from("chat-parent"),
            0,
            &[
                user_msg_at("u1", 1, "first prompt", BASE_DAY_MS + 100),
                assistant_msg_at("a1", 1, "first reply", false, BASE_DAY_MS + 200),
                user_msg_at("u2", 2, "second prompt", BASE_DAY_MS + 300),
                assistant_msg_at("a2", 2, "second reply", false, BASE_DAY_MS + 400),
            ],
        )?;

        // Fork after seq 1 (turn 1).
        let mut child = recap_chat(
            "chat-child",
            "ws-1",
            None,
            ProviderType::Antigravity,
            "Child Fork",
            ChatLifecycle::Open,
            Some("gemini-2.5-pro"),
            BASE_DAY_MS + 500,
        );

        child.parent_chat_id = Some(ChatId::from("chat-parent"));
        child.forked_from_turn = Some(1);
        child.forked_from_item_id = Some(TranscriptItemId::from("a1"));

        tx.fork_chat_record(&child, &ChatId::from("chat-parent"), 1)?;

        // Add one new turn on the forked child.
        tx.append_transcript_items(
            &ChatId::from("chat-child"),
            2,
            &[
                user_msg_at("c-u2", 2, "forked branch", BASE_DAY_MS + 600),
                assistant_msg_at("c-a2", 2, "forked answer", false, BASE_DAY_MS + 700),
            ],
        )?;

        Ok(())
    })
    .await
    .expect("seed fork");

    let query = day_recap_query();
    let q1 = query.clone();
    let snap = db
        .read(move |rx| rx.query_chat_recap(&q1))
        .await
        .expect("query fork");

    // 2 prompts from parent + 1 new prompt from child = 3 (u1 is NOT double-counted).
    assert_eq!(snap.summary.prompt_count, 3);
    assert_eq!(snap.summary.active_session_count, 2);

    // Rewind parent from seq 2 (drops turn 2 from parent).
    db.write(|tx| tx.truncate_transcript_from_seq(&ChatId::from("chat-parent"), 2))
        .await
        .expect("rewind parent");
    let q2 = query.clone();
    let after_rewind = db
        .read(move |rx| rx.query_chat_recap(&q2))
        .await
        .expect("query after rewind");
    assert_eq!(after_rewind.summary.prompt_count, 2);
}

#[tokio::test]
async fn migrates_v13_database_and_backfills_historical_stats_with_fork_and_zero_ts_handling() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("legacy_v13.sqlite");

    // Create a current DB, populate transcript_items, then downgrade to v13 by dropping
    // transcript_item_stats and setting user_version = 13 to exercise the exact v13 -> v14 path.
    {
        let db = Database::open(&db_path).expect("create seed db");

        db.write(|tx| {
            tx.upsert_workspace(
                &recap_workspace("ws-1", "Legacy", "/repo/legacy", WorkspaceType::Standard),
                None,
            )?;

            tx.upsert_chat(&recap_chat(
                "chat-legacy",
                "ws-1",
                None,
                ProviderType::Dsh,
                "Legacy Chat",
                ChatLifecycle::Open,
                Some("deepseek-reasoner"),
                BASE_DAY_MS + 100,
            ))?;

            tx.append_transcript_items(
                &ChatId::from("chat-legacy"),
                0,
                &[
                    user_msg_at("l-u1", 1, "legacy prompt", 0), // ts = 0 -> falls back to chat.created_at_ms
                    assistant_msg_at("l-a1", 1, "legacy answer", false, BASE_DAY_MS + 200),
                ],
            )?;

            Ok(())
        })
        .await
        .expect("seed legacy");

        db.shutdown().await;
    }

    {
        let raw = Connection::open(&db_path).expect("open raw sqlite");

        raw.execute_batch(
            "DROP TABLE transcript_item_stats;
             DELETE FROM app_state WHERE key = 'recap_stats_backfill_v1';
             PRAGMA user_version = 13;",
        )
        .expect("downgrade to v13");
    }

    let upgraded = Database::open(&db_path).expect("upgrade to v14");
    let (version, pending) = upgraded
        .read(|rx| Ok((rx.schema_version()?, rx.is_recap_stats_backfill_pending()?)))
        .await
        .expect("check schema and backfill");
    assert_eq!(version, CURRENT_SCHEMA_VERSION);
    assert!(pending);

    let progress = upgraded
        .write(|tx| tx.backfill_recap_stats_batch(50))
        .await
        .expect("run backfill");
    assert!(progress.done);
    assert_eq!(progress.indexed_items, 2);

    let query = day_recap_query();
    let snap = upgraded
        .read(move |rx| rx.query_chat_recap(&query))
        .await
        .expect("query migrated recap");

    assert!(snap.backfill.done);
    assert_eq!(snap.summary.prompt_count, 1);
    assert_eq!(
        snap.summary.input_chars,
        "legacy prompt".chars().count() as u64
    );
    assert_eq!(
        snap.summary.output_chars,
        "legacy answer".chars().count() as u64
    );
    assert_eq!(snap.top_harness().unwrap().name, "DeepSeek Harness");

    upgraded.shutdown().await;
}

#[tokio::test]
async fn recap_reads_provider_harness_type_from_new_options_format_and_legacy_driver_format() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("recap_harness_type.sqlite");
    let db = Database::open(&db_path).expect("open db");

    db.write(|tx| {
        tx.upsert_workspace(
            &recap_workspace("ws-recap", "Recap", "/repo/recap", WorkspaceType::Standard),
            None,
        )?;

        let mut new_claude = ProviderConfig::test("prov-new-claude", "", ProviderType::Claude);
        new_claude.icon.clear();
        tx.upsert_provider(&new_claude, BASE_DAY_MS)?;

        tx.upsert_chat(&recap_chat(
            "chat-new-claude",
            "ws-recap",
            Some("prov-new-claude"),
            ProviderType::Claude,
            "New Options Claude Chat",
            ChatLifecycle::Open,
            Some("claude-sonnet-4-6"),
            BASE_DAY_MS + 100,
        ))?;

        tx.append_transcript_items(
            &ChatId::from("chat-new-claude"),
            0,
            &[
                user_msg_at("u-new-1", 1, "hello", BASE_DAY_MS + 100),
                assistant_msg_at("a-new-1", 1, "world", false, BASE_DAY_MS + 200),
            ],
        )?;

        Ok(())
    })
    .await
    .expect("seed new-format provider");

    // Seed a legacy `$.driver` provider row directly in SQLite to verify fallback compatibility.
    {
        let raw = Connection::open(&db_path).expect("open raw sqlite");

        raw.execute(
            "INSERT INTO providers (id, sort_order, payload_json, updated_at_ms) VALUES (?1, ?2, ?3, ?4)",
            params![
                "prov-legacy-codex",
                1_i64,
                r#"{"id":"prov-legacy-codex","name":"","icon":"","enabled":true,"isBuiltin":false,"driver":"codex","config":{},"sortOrder":1}"#,
                BASE_DAY_MS as i64,
            ],
        )
        .expect("insert legacy provider row");
    }

    db.write(|tx| {
        tx.upsert_chat(&recap_chat(
            "chat-legacy-codex",
            "ws-recap",
            Some("prov-legacy-codex"),
            ProviderType::Codex,
            "Legacy Driver Codex Chat",
            ChatLifecycle::Open,
            Some("gpt-5.4"),
            BASE_DAY_MS + 300,
        ))?;

        tx.append_transcript_items(
            &ChatId::from("chat-legacy-codex"),
            0,
            &[
                user_msg_at("u-leg-1", 1, "legacy", BASE_DAY_MS + 300),
                assistant_msg_at("a-leg-1", 1, "ok", false, BASE_DAY_MS + 400),
            ],
        )?;

        Ok(())
    })
    .await
    .expect("seed legacy-format chat");

    let query = day_recap_query();
    let snap = db
        .read(move |rx| rx.query_chat_recap(&query))
        .await
        .expect("query recap");

    let claude_row = snap
        .harnesses
        .iter()
        .find(|row| row.provider_id.as_ref().map(|id| id.as_str()) == Some("prov-new-claude"))
        .expect("new claude harness row");
    assert_eq!(claude_row.icon_key, "claude");
    assert_eq!(claude_row.name, "Claude Code");

    let codex_row = snap
        .harnesses
        .iter()
        .find(|row| row.provider_id.as_ref().map(|id| id.as_str()) == Some("prov-legacy-codex"))
        .expect("legacy codex harness row");
    assert_eq!(codex_row.icon_key, "codex");
    assert_eq!(codex_row.name, "Codex");

    let claude_session = snap
        .top_sessions
        .iter()
        .find(|row| row.chat_id.as_str() == "chat-new-claude")
        .expect("new claude top session");
    assert_eq!(claude_session.harness_icon_key, "claude");
    assert_eq!(claude_session.harness_name, "Claude Code");

    db.shutdown().await;
}
