use nmd_base::id::{
    BotId, ChatId, ExternalChatId, ProviderId, SubagentId, ToolCallId, TranscriptItemId,
    WorkspaceId,
};
use nmd_protocol::chat::{
    AssistantMessageItem, PrecomputedToolDiff, SubagentItem, SubagentStatus, SubagentSummary,
    ThoughtItem, ToolCallItem, ToolCallStatus, ToolCallType, ToolDiff, ToolDiffChangeType,
    TranscriptItem, TurnOutcome, TurnStatusItem, UserMessageItem,
};
use nmd_protocol::chat_recap::{ChatRecapQuery, RecapBucketRange, RecapGranularity};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::{ChatLifecycle, ChatType, WorkspaceType};
use nmd_storage::provider::{
    AntigravityProviderOptions, ClaudeProviderOptions, CodexProviderOptions, DshProviderOptions,
    ProviderConfig, ProviderOptions,
};
use nmd_storage::records::{ChatRecord, WorkspaceConfig};
use nmd_storage::{CURRENT_SCHEMA_VERSION, Database};
use rusqlite::Connection;
use tempfile::TempDir;

const DAY_MS: u64 = 24 * 60 * 60 * 1_000;
const BASE_DAY_MS: u64 = 1_766_534_400_000; // 2025-12-24 00:00:00 UTC

fn make_workspace(
    id: &str,
    name: &str,
    path: &str,
    workspace_type: WorkspaceType,
    ts: u64,
) -> WorkspaceConfig {
    WorkspaceConfig {
        id: WorkspaceId::from(id),
        name: name.to_string(),
        root_path: path.to_string(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type,
        bot_id: (workspace_type == WorkspaceType::BotHome)
            .then(|| BotId::from(format!("bot-{id}"))),
        temporary: false,
        pinned: false,
        created_at_ms: ts,
        updated_at_ms: ts,
    }
}

fn make_provider(id: &str, provider_type: ProviderType, name: &str, icon: &str) -> ProviderConfig {
    let options = match provider_type {
        ProviderType::Antigravity => {
            ProviderOptions::Antigravity(AntigravityProviderOptions::default())
        }
        ProviderType::Claude => ProviderOptions::Claude(ClaudeProviderOptions::default()),
        ProviderType::Codex => ProviderOptions::Codex(CodexProviderOptions::default()),
        ProviderType::Dsh => ProviderOptions::Dsh(DshProviderOptions::default()),
        ProviderType::Acp => ProviderOptions::Acp(Default::default()),
    };

    ProviderConfig {
        id: ProviderId::from(id),
        name: name.to_string(),
        icon: icon.to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: true,
        options,
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 0,
    }
}

#[allow(clippy::too_many_arguments)]
fn make_chat(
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
        chat_id: ChatId::from(chat_id),
        workspace_id: WorkspaceId::from(workspace_id),
        provider_id: provider_id.map(ProviderId::from),
        provider_type,
        external_chat_id: ExternalChatId::from(format!("ext-{chat_id}")),
        cwd: "/tmp/repo".to_string(),
        title: title.to_string(),
        custom_title: None,
        lifecycle,
        hibernated: false,
        pinned: false,
        chat_type: ChatType::Main,
        parent_chat_id: None,
        forked_from_turn: None,
        forked_from_item_id: None,
        pending_handoff_text: None,
        tab_order: 0,
        last_mode_id: None,
        last_model_id: model_id.map(ToString::to_string),
        last_thought_level: None,
        usage: None,
        plan: Vec::new(),
        backend_meta: Default::default(),
        created_at_ms,
        updated_at_ms: created_at_ms + 1_000,
        last_activity_at_ms: Some(created_at_ms + 1_000),
        archived_at_ms: (lifecycle == ChatLifecycle::Archived).then_some(created_at_ms + 1_000),
    }
}

fn user_item(id: &str, turn: u32, text: &str, ts: u64) -> TranscriptItem {
    TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: TranscriptItemId::from(id),
        turn,
        text: text.to_string(),
        attachments: Vec::new(),
        references: None,
        created_at_ms: ts,
    }))
}

fn assistant_item(id: &str, turn: u32, text: &str, ts: u64) -> TranscriptItem {
    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
        id: TranscriptItemId::from(id),
        turn,
        text: text.to_string(),
        images: None,
        async_questions: None,
        streaming: false,
        created_at_ms: ts,
    }))
}

fn thought_item(id: &str, turn: u32, text: &str, ts: u64) -> TranscriptItem {
    TranscriptItem::Thought(Box::new(ThoughtItem {
        id: TranscriptItemId::from(id),
        turn,
        text: text.to_string(),
        streaming: false,
        created_at_ms: ts,
    }))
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
        created_at_ms: ts,
    }))
}

fn turn_status_item(
    id: &str,
    turn: u32,
    outcome: TurnOutcome,
    duration_ms: u64,
    ts: u64,
) -> TranscriptItem {
    TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
        id: TranscriptItemId::from(id),
        turn,
        status: outcome,
        started_at_ms: ts.saturating_sub(duration_ms),
        ended_at_ms: ts,
        duration_ms,
        plan: None,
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

#[tokio::test]
async fn aggregates_core_metrics_deltas_harnesses_bots_and_cache_preservation() {
    let db = Database::open_in_memory().expect("open in-memory db");

    db.write(|tx| {
        tx.upsert_provider(
            &make_provider("p-claude", ProviderType::Claude, "Claude Code", "claude"),
            0,
        )?;

        tx.upsert_provider(
            &make_provider("p-codex", ProviderType::Codex, "Codex", "codex"),
            1,
        )?;

        tx.upsert_workspace(
            &make_workspace(
                "ws-alpha",
                "Alpha",
                "/repo/alpha",
                WorkspaceType::Standard,
                BASE_DAY_MS,
            ),
            None,
        )?;

        tx.upsert_workspace(
            &make_workspace(
                "ws-beta",
                "Beta",
                "/repo/beta",
                WorkspaceType::Standard,
                BASE_DAY_MS,
            ),
            None,
        )?;

        tx.upsert_workspace(
            &make_workspace(
                "ws-bot",
                "Bot Home",
                "/repo/bot",
                WorkspaceType::BotHome,
                BASE_DAY_MS,
            ),
            None,
        )?;

        // Previous week activity on chat-prev (closed, created before current week).
        let prev_ts = BASE_DAY_MS - 2 * DAY_MS + 1_000;

        tx.upsert_chat(&make_chat(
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
                user_item("p-u1", 1, "hello", prev_ts + 10),
                assistant_item("p-a1", 1, "world12345", prev_ts + 20),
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

        tx.upsert_chat(&make_chat(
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
                user_item("c1-u1", 1, "你好世界", day0 + 100), // 4 chars
                thought_item("c1-th1", 1, "深度思考过程", day0 + 200), // 6 chars (separate from output)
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
                assistant_item("c1-a1", 1, "已经完成修改", day0 + 500), // 6 chars
                turn_status_item("c1-ts1", 1, TurnOutcome::Completed, 4_000, day0 + 600),
                user_item("c1-u2", 2, "继续优化", day1 + 100), // 4 chars
                assistant_item("c1-a2", 2, "优化完毕!", day1 + 200), // 5 chars
                turn_status_item("c1-ts2", 2, TurnOutcome::Completed, 10_000, day1 + 300),
                TranscriptItem::Subagent(Box::new(SubagentItem {
                    id: TranscriptItemId::from("c1-sub1"),
                    summary: SubagentSummary {
                        subagent_id: SubagentId::from("sa-1"),
                        parent_subagent_id: None,
                        turn: 2,
                        label: "Code reviewer".to_string(),
                        agent_type: Some("research".to_string()),
                        model: None,
                        effort: None,
                        status: SubagentStatus::Completed,
                        started_at_ms: day1 + 120,
                        settled_at_ms: Some(day1 + 180),
                        tokens: None,
                        tool_count: Some(4),
                        current_operation: None,
                        last_message: None,
                        error: None,
                        is_background: false,
                        can_stop: false,
                        has_transcript: true,
                    },
                    created_at_ms: day1 + 120,
                })),
            ],
        )?;

        tx.upsert_chat(&make_chat(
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
                user_item("c2-u1", 1, "run tests", day1 + 500), // 9 chars
                tool_item(
                    "c2-tc1",
                    1,
                    "shell",
                    ToolCallType::Execute,
                    ToolCallStatus::Completed,
                    None,
                    day1 + 600,
                ),
                assistant_item("c2-a1", 1, "all green", day1 + 700), // 9 chars
            ],
        )?;

        // Bot home chat (should be excluded by default, included when include_bots = true).
        tx.upsert_chat(&make_chat(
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
                user_item("b-u1", 1, "bot prompt", day0 + 700),
                assistant_item("b-a1", 1, "bot reply", day0 + 800),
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
            &make_workspace(
                "ws-1",
                "Repo",
                "/repo",
                WorkspaceType::Standard,
                BASE_DAY_MS,
            ),
            None,
        )?;

        let parent = make_chat(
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
                user_item("u1", 1, "first prompt", BASE_DAY_MS + 100),
                assistant_item("a1", 1, "first reply", BASE_DAY_MS + 200),
                user_item("u2", 2, "second prompt", BASE_DAY_MS + 300),
                assistant_item("a2", 2, "second reply", BASE_DAY_MS + 400),
            ],
        )?;

        // Fork after seq 1 (turn 1).
        let mut child = make_chat(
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
                user_item("c-u2", 2, "forked branch", BASE_DAY_MS + 600),
                assistant_item("c-a2", 2, "forked answer", BASE_DAY_MS + 700),
            ],
        )?;

        Ok(())
    })
    .await
    .expect("seed fork");

    let query = ChatRecapQuery {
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
    };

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
                &make_workspace(
                    "ws-1",
                    "Legacy",
                    "/repo/legacy",
                    WorkspaceType::Standard,
                    BASE_DAY_MS,
                ),
                None,
            )?;

            tx.upsert_chat(&make_chat(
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
                    user_item("l-u1", 1, "legacy prompt", 0), // ts = 0 -> falls back to chat.created_at_ms
                    assistant_item("l-a1", 1, "legacy answer", BASE_DAY_MS + 200),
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

    let query = ChatRecapQuery {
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
    };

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
