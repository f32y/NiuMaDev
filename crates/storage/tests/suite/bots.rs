use nmd_base::FieldPatch;
use nmd_base::id::{
    BotAutomationId, BotAutomationRunId, BotId, BotItemId, ChatId, ExternalChatId, ProviderId,
    WorkspaceId,
};
use nmd_protocol::bot::{
    BotActorType, BotAutomationPatch, BotAutomationPrecheck, BotAutomationPrecheckResult,
    BotAutomationRecord, BotAutomationRunPatch, BotAutomationRunRecord, BotAutomationRunStatus,
    BotAutomationSchedule, BotAutomationTargetMode, BotAutomationTriggerType, BotItemCreateInput,
    BotItemEventType, BotItemLink, BotItemLinkType, BotItemQuestion, BotItemStatus,
    BotItemUpdateInput, BotRecord, BotRecordPatch, BotSessionMeta, BotSessionMode,
    DEFAULT_BOT_MISSED_RUN_GRACE_MS,
};
use nmd_protocol::chat::ChatBackendMeta;
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::{ChatLifecycle, ChatType, WorkspaceType};
use nmd_storage::provider::{ClaudeProviderOptions, ProviderConfig, ProviderOptions};
use nmd_storage::records::{
    ChatListFilter, ChatRecord, GlobalSearchQuery, GlobalSearchScope, WorkspaceConfig,
};
use nmd_storage::secret_cipher::SecretCipher;
use nmd_storage::{CURRENT_SCHEMA_VERSION, Database, StorageError};
use rusqlite::Connection;
use serde_json::json;
use tempfile::tempdir;

fn make_provider(id: &str) -> ProviderConfig {
    ProviderConfig {
        id: ProviderId::from(id),
        name: "Claude".to_string(),
        icon: "claude".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: true,
        options: ProviderOptions::Claude(ClaudeProviderOptions {
            binary_path: String::new(),
            config_dir: String::new(),
            allow_bypass_permissions: false,
            extra_args: vec![],
            debug_log: false,
            custom_api: None,
        }),
        env: vec![],
        models: None,
        prompt_cache_ttl: None,
        sort_order: 0,
    }
}

fn make_standard_workspace(id: &str, path: &str) -> WorkspaceConfig {
    WorkspaceConfig {
        id: WorkspaceId::from(id),
        name: "Main Repo".to_string(),
        root_path: path.to_string(),
        additional_dirs: vec![],
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 100,
        updated_at_ms: 100,
    }
}

fn make_bot_and_home(
    bot_id: &str,
    slug: &str,
    ws_id: &str,
    provider_id: &str,
    path: &str,
) -> (WorkspaceConfig, BotRecord) {
    let home = WorkspaceConfig {
        id: WorkspaceId::from(ws_id),
        name: format!("Bot {slug}"),
        root_path: path.to_string(),
        additional_dirs: vec![],
        trust_policy: None,
        default_provider_id: Some(ProviderId::from(provider_id)),
        workspace_type: WorkspaceType::BotHome,
        bot_id: Some(BotId::from(bot_id)),
        temporary: false,
        pinned: false,
        created_at_ms: 200,
        updated_at_ms: 200,
    };

    let bot = BotRecord {
        id: BotId::from(bot_id),
        name: format!("Bot {slug}"),
        slug: slug.to_string(),
        workspace_id: WorkspaceId::from(ws_id),
        provider_id: ProviderId::from(provider_id),
        model_override: None,
        thought_level_override: None,
        permission_mode: None,
        avatar_emoji: Some("🤖".to_string()),
        avatar_color: Some("#3b82f6".to_string()),
        home_chat_id: None,
        first_run: true,
        paused: false,
        sort_order: 0,
        config: json!({}),
        created_at_ms: 200,
        updated_at_ms: 200,
    };

    (home, bot)
}

fn make_chat(chat_id: &str, ws_id: &str, provider_id: &str, bot_id: Option<&str>) -> ChatRecord {
    ChatRecord {
        chat_id: ChatId::from(chat_id),
        workspace_id: WorkspaceId::from(ws_id),
        provider_id: Some(ProviderId::from(provider_id)),
        provider_type: ProviderType::Claude,
        external_chat_id: ExternalChatId::from(format!("ext-{chat_id}")),
        cwd: "/tmp/cwd".to_string(),
        title: format!("Chat {chat_id}"),
        custom_title: None,
        lifecycle: ChatLifecycle::Open,
        hibernated: false,
        pinned: false,
        chat_type: ChatType::Main,
        parent_chat_id: None,
        forked_from_turn: None,
        forked_from_item_id: None,
        pending_handoff_text: None,
        tab_order: 0,
        last_mode_id: None,
        last_model_id: None,
        last_thought_level: None,
        usage: None,
        plan: vec![],
        backend_meta: ChatBackendMeta {
            bot_session: bot_id.map(|id| BotSessionMeta {
                bot_id: BotId::from(id),
                mode: BotSessionMode::Normal,
                is_home_chat: true,
                automation_id: None,
                automation_run_id: None,
            }),
            ..ChatBackendMeta::default()
        },
        created_at_ms: 300,
        updated_at_ms: 300,
        last_activity_at_ms: Some(300),
        archived_at_ms: None,
    }
}

#[test]
fn v12_to_v13_migration_preserves_existing_workspaces_and_adds_bot_tables() {
    let dir = tempdir().expect("temp dir");
    let db_path = dir.path().join("upgrade_v12_v13.sqlite");

    {
        let _ = Database::open_and_hydrate(&db_path, |tx| {
            tx.save_provider_with_secrets(
                &make_provider("claude"),
                &SecretCipher::ephemeral(),
                100,
            )?;

            tx.upsert_workspace(&make_standard_workspace("ws-std", "/repo/std"), Some(0))?;
            tx.upsert_chat(&make_chat("chat-std", "ws-std", "claude", None))?;

            Ok(())
        })
        .expect("seed v13");
    }

    // Downgrade file back to v12 shape.
    {
        let raw = Connection::open(&db_path).expect("open raw sqlite");

        raw.execute_batch(
            "PRAGMA foreign_keys = OFF;
             DROP TABLE bot_memory_history;
             DROP TABLE bot_automation_runs;
             DROP TABLE bot_automations;
             DROP TABLE bot_item_events;
             DROP TABLE bot_items;
             DROP TABLE bots;
             DROP TABLE workspaces;
             CREATE TABLE workspaces (
               id                   TEXT PRIMARY KEY,
               name                 TEXT NOT NULL,
               root_path            TEXT NOT NULL,
               root_path_key        TEXT NOT NULL UNIQUE,
               additional_dirs_json TEXT NOT NULL DEFAULT '[]',
               trust_policy         TEXT,
               default_provider_id  TEXT REFERENCES providers(id) ON DELETE SET NULL,
               temporary            INTEGER NOT NULL DEFAULT 0,
               pinned               INTEGER NOT NULL DEFAULT 0,
               sort_order           INTEGER NOT NULL DEFAULT 0,
               created_at_ms        INTEGER NOT NULL,
               updated_at_ms        INTEGER NOT NULL,
               removed_at_ms        INTEGER
             );
             INSERT INTO workspaces (
               id, name, root_path, root_path_key, additional_dirs_json,
               temporary, pinned, sort_order, created_at_ms, updated_at_ms
             ) VALUES ('ws-std', 'Workspace', '/repo/std', '/repo/std', '[]', 0, 0, 0, 100, 100);
             PRAGMA user_version = 12;
             PRAGMA foreign_keys = ON;",
        )
        .expect("downgrade to v12");
    }

    // Reopen and verify v12 -> v13 migration succeeds cleanly without data loss.
    let _ = Database::open_and_hydrate(&db_path, |tx| {
        let rx = tx.read();
        assert_eq!(rx.schema_version()?, CURRENT_SCHEMA_VERSION);
        let workspaces = rx.list_workspaces()?;
        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0].id, WorkspaceId::from("ws-std"));
        assert_eq!(workspaces[0].workspace_type, WorkspaceType::Standard);
        assert_eq!(workspaces[0].bot_id, None);
        let chats = rx.list_chats(&ChatListFilter::default())?;
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].chat_id, ChatId::from("chat-std"));
        assert!(rx.list_bots()?.is_empty());

        Ok(())
    })
    .expect("migrate v12 -> v13");
}

#[test]
fn bot_home_workspace_is_isolated_from_standard_workspace_views_and_cascades_on_delete() {
    let cipher = SecretCipher::ephemeral();

    let std_ws = make_standard_workspace("ws-std", "/repo/main");
    let (bot_ws, bot) =
        make_bot_and_home("bot-1", "scout", "ws-bot-1", "claude", "/data/bots/scout");

    let _ = Database::open_in_memory_and_hydrate(|tx| {
        tx.save_provider_with_secrets(&make_provider("claude"), &cipher, 100)?;
        tx.upsert_workspace(&std_ws, Some(0))?;
        tx.create_bot_with_home_workspace(&bot_ws, &bot)?;
        tx.upsert_chat(&make_chat("chat-std", "ws-std", "claude", None))?;
        tx.upsert_chat(&make_chat("chat-bot", "ws-bot-1", "claude", Some("bot-1")))?;

        tx.update_bot(
            &bot.id,
            BotRecordPatch {
                home_chat_id: FieldPatch::Set(ChatId::from("chat-bot")),
                name: Some("Scout Prime".to_string()),
                ..BotRecordPatch::default()
            },
            500,
        )?;

        {
            let rx = tx.read();
            let std_list = rx.list_workspaces()?;
            assert_eq!(std_list.len(), 1);
            assert_eq!(std_list[0].id, std_ws.id);
            let bot_homes = rx.list_bot_home_workspaces()?;
            assert_eq!(bot_homes.len(), 1);
            assert_eq!(bot_homes[0].id, bot_ws.id);
            assert_eq!(bot_homes[0].name, "Scout Prime");
            assert_eq!(bot_homes[0].workspace_type, WorkspaceType::BotHome);
            assert_eq!(bot_homes[0].bot_id, Some(bot.id.clone()));

            // Targeted get_workspace still finds the bot home workspace.
            assert!(rx.get_workspace(&bot_ws.id)?.is_some());

            // Storage stats exclude bot home from user workspace count.
            assert_eq!(rx.get_storage_stats()?.workspace_count, 1);

            // Quick search workspace list excludes bot home directories.
            let search = rx.global_search(&GlobalSearchQuery {
                raw_query: "Scout".to_string(),
                scope: GlobalSearchScope::All,
                ..GlobalSearchQuery::default()
            })?;
            assert!(search.workspaces.is_empty());

            // Default list_chats hides bot chats; targeted workspace_id or include_bot_homes sees them.
            let default_chats = rx.list_chats(&ChatListFilter::default())?;
            assert_eq!(default_chats.len(), 1);
            assert_eq!(default_chats[0].chat_id, ChatId::from("chat-std"));

            let bot_chats = rx.list_chats(&ChatListFilter {
                workspace_id: Some(bot_ws.id.clone()),
                ..ChatListFilter::default()
            })?;

            assert_eq!(bot_chats.len(), 1);
            assert_eq!(bot_chats[0].chat_id, ChatId::from("chat-bot"));
            assert_eq!(
                bot_chats[0]
                    .backend_meta
                    .bot_session
                    .as_ref()
                    .map(|m| m.bot_id.as_str()),
                Some("bot-1")
            );

            let all_chats = rx.list_chats(&ChatListFilter {
                include_bot_homes: true,
                ..ChatListFilter::default()
            })?;
            assert_eq!(all_chats.len(), 2);
        }

        // Deleting the bot cascades its workspace and chats cleanly.
        let deleted_chats = tx.delete_bot(&bot.id)?;
        assert_eq!(deleted_chats, vec![ChatId::from("chat-bot")]);
        let rx = tx.read();
        assert!(rx.list_bots()?.is_empty());
        assert!(rx.list_bot_home_workspaces()?.is_empty());
        assert!(rx.get_workspace(&bot_ws.id)?.is_none());
        assert_eq!(rx.list_workspaces()?.len(), 1);

        Ok(())
    })
    .expect("verify isolation and cascade");
}

#[test]
fn bot_items_enforce_per_bot_numbering_optimistic_locking_and_question_answering() {
    let cipher = SecretCipher::ephemeral();

    let (ws_a, bot_a) = make_bot_and_home("bot-a", "alpha", "ws-bot-a", "claude", "/bots/alpha");
    let (ws_b, bot_b) = make_bot_and_home("bot-b", "beta", "ws-bot-b", "claude", "/bots/beta");

    let _ = Database::open_in_memory_and_hydrate(|tx| {
        tx.save_provider_with_secrets(&make_provider("claude"), &cipher, 100)?;
        tx.create_bot_with_home_workspace(&ws_a, &bot_a)?;
        tx.create_bot_with_home_workspace(&ws_b, &bot_b)?;

        let item_a1 = tx.create_bot_item(BotItemCreateInput {
            id: BotItemId::from("item-a1"),
            bot_id: bot_a.id.clone(),
            origin_chat_id: None,
            title: "Investigate flaky CI".to_string(),
            description: "Check retry loop".to_string(),
            done_means: "Green PR".to_string(),
            status: BotItemStatus::Working,
            wait_note: None,
            question: None,
            links: vec![],
            actor_type: BotActorType::Bot,
            now_ms: 1_000,
        })?;
        assert_eq!(item_a1.number, 1);
        assert_eq!(item_a1.version, 1);

        let item_a2 = tx.create_bot_item(BotItemCreateInput {
            id: BotItemId::from("item-a2"),
            bot_id: bot_a.id.clone(),
            origin_chat_id: None,
            title: "Release notes".to_string(),
            description: String::new(),
            done_means: String::new(),
            status: BotItemStatus::Planned,
            wait_note: None,
            question: None,
            links: vec![],
            actor_type: BotActorType::Bot,
            now_ms: 1_100,
        })?;
        assert_eq!(item_a2.number, 2);

        let item_b1 = tx.create_bot_item(BotItemCreateInput {
            id: BotItemId::from("item-b1"),
            bot_id: bot_b.id.clone(),
            origin_chat_id: None,
            title: "Other bot task".to_string(),
            description: String::new(),
            done_means: String::new(),
            status: BotItemStatus::Working,
            wait_note: None,
            question: None,
            links: vec![],
            actor_type: BotActorType::Bot,
            now_ms: 1_200,
        })?;
        assert_eq!(item_b1.number, 1);

        // Transition item_a1 to NeedsYou with expected_version = 1.
        let updated = tx.update_bot_item(
            &item_a1.id,
            BotItemUpdateInput {
                expected_version: Some(1),
                status: Some(BotItemStatus::NeedsYou),
                question: FieldPatch::Set(BotItemQuestion {
                    ask: "Should we disable retry?".to_string(),
                    options: vec!["Yes".to_string(), "Keep retry".to_string()],
                    answered_text: None,
                    answered_at_ms: None,
                }),
                append_links: vec![BotItemLink {
                    link_type: BotItemLinkType::Pr,
                    target: "https://github.com/acme/repo/pull/42".to_string(),
                    label: Some("#42".to_string()),
                }],
                comment: Some("Found root cause in test harness".to_string()),
                actor_type: Some(BotActorType::Bot),
                now_ms: 2_000,
                ..BotItemUpdateInput::default()
            },
        )?;

        assert_eq!(updated.version, 2);
        assert_eq!(updated.status, BotItemStatus::NeedsYou);
        assert_eq!(updated.links.len(), 1);

        // Stale expected_version must be rejected with StorageError::Conflict.
        let conflict = tx.update_bot_item(
            &item_a1.id,
            BotItemUpdateInput {
                expected_version: Some(1),
                status: Some(BotItemStatus::Done),
                now_ms: 2_100,
                ..BotItemUpdateInput::default()
            },
        );
        assert!(matches!(conflict, Err(StorageError::Conflict(_))));

        let counts = tx.read().count_bot_needs_you_items()?;
        assert_eq!(counts.get(&bot_a.id), Some(&1));
        assert_eq!(counts.get(&bot_b.id), None);

        // Owner answers the question -> item moves back to Working and bumps version to 3.
        let answered = tx.answer_bot_item_question(&item_a1.id, "Keep retry", Some(2), 3_000)?;
        assert_eq!(answered.version, 3);
        assert_eq!(answered.status, BotItemStatus::Working);
        assert_eq!(
            answered
                .question
                .as_ref()
                .and_then(|q| q.answered_text.as_deref()),
            Some("Keep retry")
        );

        assert!(tx.read().count_bot_needs_you_items()?.is_empty());
        let events = tx.read().list_bot_item_events(&item_a1.id, None)?;
        let event_types: Vec<BotItemEventType> = events.iter().map(|e| e.event_type).collect();

        assert_eq!(
            event_types,
            vec![
                BotItemEventType::Created,
                BotItemEventType::StatusChanged,
                BotItemEventType::Comment,
                BotItemEventType::Asked,
                BotItemEventType::Linked,
                BotItemEventType::Answered,
            ]
        );

        Ok(())
    })
    .expect("items lifecycle");
}

#[test]
fn bot_automations_due_queries_runs_pruning_and_memory_history_retention() {
    let cipher = SecretCipher::ephemeral();

    let (ws, bot) = make_bot_and_home("bot-auto", "cronbot", "ws-bot-auto", "claude", "/bots/cron");

    let _ = Database::open_in_memory_and_hydrate(|tx| {
        tx.save_provider_with_secrets(&make_provider("claude"), &cipher, 100)?;
        tx.create_bot_with_home_workspace(&ws, &bot)?;

        let due_auto = BotAutomationRecord {
            id: BotAutomationId::from("auto-due"),
            bot_id: bot.id.clone(),
            name: "Morning digest".to_string(),
            prompt: "Summarize PRs".to_string(),
            schedule: BotAutomationSchedule::Weekdays { hour: 9, minute: 0 },
            timezone: None,
            target_mode: BotAutomationTargetMode::HomeChat,
            precheck: Some(BotAutomationPrecheck {
                command: "echo ok".to_string(),
                timeout_secs: 30,
            }),
            enabled: true,
            once: false,
            missed_run_grace_ms: DEFAULT_BOT_MISSED_RUN_GRACE_MS,
            next_run_at_ms: Some(1_000),
            last_run_at_ms: None,
            created_at_ms: 500,
            updated_at_ms: 500,
        };

        let disabled_auto = BotAutomationRecord {
            id: BotAutomationId::from("auto-disabled"),
            enabled: false,
            next_run_at_ms: Some(900),
            ..due_auto.clone()
        };

        let future_auto = BotAutomationRecord {
            id: BotAutomationId::from("auto-future"),
            next_run_at_ms: Some(5_000),
            ..due_auto.clone()
        };

        tx.upsert_bot_automation(&due_auto)?;
        tx.upsert_bot_automation(&disabled_auto)?;
        tx.upsert_bot_automation(&future_auto)?;
        let due = tx.read().list_due_bot_automations(2_000)?;
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, due_auto.id);

        // Create 5 runs with retention_limit = 3.
        for idx in 1..=5u64 {
            let run = BotAutomationRunRecord {
                id: BotAutomationRunId::from(format!("run-{idx}")),
                automation_id: due_auto.id.clone(),
                bot_id: bot.id.clone(),
                trigger_type: BotAutomationTriggerType::Scheduled,
                status: if idx == 5 {
                    BotAutomationRunStatus::Running
                } else {
                    BotAutomationRunStatus::Succeeded
                },
                scheduled_for_ms: idx * 1_000,
                started_at_ms: Some(idx * 1_000 + 10),
                finished_at_ms: if idx == 5 {
                    None
                } else {
                    Some(idx * 1_000 + 50)
                },
                chat_id: None,
                precheck: None,
                summary_text: None,
                error_text: None,
                created_at_ms: idx * 1_000,
            };
            tx.create_bot_automation_run(&run, 3)?;
        }

        let runs = tx.read().list_bot_automation_runs(&due_auto.id, 10)?;
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0].id, BotAutomationRunId::from("run-5"));
        assert_eq!(runs[2].id, BotAutomationRunId::from("run-3"));
        let active = tx.read().list_non_terminal_bot_automation_runs()?;
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, BotAutomationRunId::from("run-5"));

        // Finish run-5 with precheck metadata and update automation next_run_at_ms.
        let finished = tx.update_bot_automation_run(
            &BotAutomationRunId::from("run-5"),
            BotAutomationRunPatch {
                status: Some(BotAutomationRunStatus::SkippedPrecheck),
                finished_at_ms: FieldPatch::Set(5_100),
                precheck: FieldPatch::Set(BotAutomationPrecheckResult {
                    command: "echo ok".to_string(),
                    exit_code: Some(1),
                    timed_out: false,
                    duration_ms: 12,
                    stdout: String::new(),
                    stderr: "nothing to do".to_string(),
                    truncated: false,
                    error: None,
                }),
                ..BotAutomationRunPatch::default()
            },
        )?;
        assert_eq!(finished.status, BotAutomationRunStatus::SkippedPrecheck);
        assert!(
            tx.read()
                .list_non_terminal_bot_automation_runs()?
                .is_empty()
        );

        let updated_auto = tx.update_bot_automation(
            &due_auto.id,
            BotAutomationPatch {
                next_run_at_ms: FieldPatch::Set(9_000),
                last_run_at_ms: FieldPatch::Set(5_100),
                ..BotAutomationPatch::default()
            },
            5_100,
        )?;
        assert_eq!(updated_auto.next_run_at_ms, Some(9_000));

        // Append 4 memory history rows with retention_limit = 2.
        for idx in 1..=4u64 {
            tx.append_bot_memory_history(
                &bot.id,
                BotActorType::Bot,
                None,
                &format!("Edit #{idx}"),
                &format!("before-{idx}"),
                &format!("after-{idx}"),
                idx * 100,
                2,
            )?;
        }

        let history = tx.read().list_bot_memory_history(&bot.id, 10)?;
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].summary, "Edit #4");
        assert_eq!(history[0].before_text, "before-4");
        assert_eq!(history[1].summary, "Edit #3");
        let single = tx
            .read()
            .get_bot_memory_history_entry(history[0].id)?
            .expect("entry by id");
        assert_eq!(single.after_text, "after-4");

        Ok(())
    })
    .expect("automations and memory history");
}
