use nmd_base::FieldPatch;
use nmd_base::id::{
    BotAutomationId, BotAutomationRunId, BotId, BotItemId, ChatId, ProviderId, WorkspaceId,
};
use nmd_protocol::bot::{
    BotActorType, BotAutomationPatch, BotAutomationPipeline, BotAutomationPrecheck,
    BotAutomationPrecheckResult, BotAutomationRecord, BotAutomationRunPatch,
    BotAutomationRunRecord, BotAutomationRunStatus, BotAutomationSchedule, BotAutomationTargetMode,
    BotAutomationTriggerType, BotItemCreateInput, BotItemEventType, BotItemLink, BotItemLinkType,
    BotItemQuestion, BotItemStatus, BotItemUpdateInput, BotPipelineItemRun, BotPipelineItemStatus,
    BotPipelineSummaryConfig, BotPipelineTarget, BotPipelineTaskRun, BotPipelineTaskStatus,
    BotRecord, BotRecordPatch, BotScriptMode, BotSessionMeta, BotSessionMode, BotSummaryMode,
    DEFAULT_BOT_MISSED_RUN_GRACE_MS,
};
use nmd_protocol::chat::ChatBackendMeta;
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::WorkspaceType;
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::{
    ChatListFilter, ChatRecord, GlobalSearchQuery, GlobalSearchScope, WorkspaceConfig,
};
use nmd_storage::secret_cipher::SecretCipher;
use nmd_storage::{Database, StorageError};
use serde_json::json;

use super::sqlite_fixtures::run_migration_roundtrip;

fn claude_provider() -> ProviderConfig {
    ProviderConfig::test("claude", "Claude", ProviderType::Claude)
}

fn make_bot_and_home(
    bot_id: &str,
    slug: &str,
    ws_id: &str,
    provider_id: &str,
    path: &str,
) -> (WorkspaceConfig, BotRecord) {
    let home = WorkspaceConfig {
        default_provider_id: Some(ProviderId::from(provider_id)),
        workspace_type: WorkspaceType::BotHome,
        bot_id: Some(BotId::from(bot_id)),
        created_at_ms: 200,
        updated_at_ms: 200,
        ..WorkspaceConfig::test(ws_id, format!("Bot {slug}"), path)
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

fn make_bot_chat(
    chat_id: &str,
    ws_id: &str,
    provider_id: &str,
    bot_id: Option<&str>,
) -> ChatRecord {
    ChatRecord {
        title: format!("Chat {chat_id}"),
        backend_meta: ChatBackendMeta {
            bot_session: bot_id.map(|id| BotSessionMeta {
                bot_id: BotId::from(id),
                mode: BotSessionMode::Normal,
                is_home_chat: true,
                is_worker_session: false,
                automation_id: None,
                automation_run_id: None,
            }),
            ..ChatBackendMeta::default()
        },
        created_at_ms: 300,
        updated_at_ms: 300,
        last_activity_at_ms: Some(300),
        ..ChatRecord::test(chat_id, ws_id, Some(provider_id), "/tmp/cwd")
    }
}

fn make_item_input(
    id: &str,
    bot_id: &BotId,
    title: &str,
    status: BotItemStatus,
    now_ms: u64,
) -> BotItemCreateInput {
    BotItemCreateInput {
        id: BotItemId::from(id),
        bot_id: bot_id.clone(),
        origin_chat_id: None,
        title: title.to_string(),
        description: String::new(),
        done_means: String::new(),
        status,
        wait_note: None,
        question: None,
        links: vec![],
        actor_type: BotActorType::Bot,
        now_ms,
    }
}

#[test]
fn v12_to_v13_migration_preserves_existing_workspaces_and_adds_bot_tables() {
    run_migration_roundtrip(
        "upgrade_v12_v13.sqlite",
        |tx| {
            tx.save_provider_with_secrets(&claude_provider(), &SecretCipher::ephemeral(), 100)?;
            tx.upsert_workspace(
                &WorkspaceConfig::test("ws-std", "Main Repo", "/repo/std"),
                Some(0),
            )?;
            tx.upsert_chat(&make_bot_chat("chat-std", "ws-std", "claude", None))?;

            Ok(())
        },
        "PRAGMA foreign_keys = OFF;
         DROP TABLE bot_memory_history;
         DROP TABLE bot_automation_runs;
         DROP TABLE bot_automations;
         DROP TABLE bot_item_events;
         DROP TABLE bot_items;
         DROP TABLE bots;
         DROP TABLE workspaces;
         CREATE TABLE workspaces (
           id TEXT PRIMARY KEY, name TEXT NOT NULL, root_path TEXT NOT NULL,
           root_path_key TEXT NOT NULL UNIQUE, additional_dirs_json TEXT NOT NULL DEFAULT '[]',
           trust_policy TEXT, default_provider_id TEXT REFERENCES providers(id) ON DELETE SET NULL,
           temporary INTEGER NOT NULL DEFAULT 0, pinned INTEGER NOT NULL DEFAULT 0,
           sort_order INTEGER NOT NULL DEFAULT 0, created_at_ms INTEGER NOT NULL,
           updated_at_ms INTEGER NOT NULL, removed_at_ms INTEGER
         );
         INSERT INTO workspaces (
           id, name, root_path, root_path_key, additional_dirs_json,
           temporary, pinned, sort_order, created_at_ms, updated_at_ms
         ) VALUES ('ws-std', 'Workspace', '/repo/std', '/repo/std', '[]', 0, 0, 0, 100, 100);
         PRAGMA user_version = 12;
         PRAGMA foreign_keys = ON;",
        |tx| {
            let rx = tx.read();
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
        },
    );
}

#[test]
fn bot_home_workspace_is_isolated_from_standard_workspace_views_and_cascades_on_delete() {
    let cipher = SecretCipher::ephemeral();
    let std_ws = WorkspaceConfig::test("ws-std", "Main Repo", "/repo/main");
    let (bot_ws, bot) =
        make_bot_and_home("bot-1", "scout", "ws-bot-1", "claude", "/data/bots/scout");

    let _ = Database::open_in_memory_and_hydrate(|tx| {
        tx.save_provider_with_secrets(&claude_provider(), &cipher, 100)?;
        tx.upsert_workspace(&std_ws, Some(0))?;
        tx.create_bot_with_home_workspace(&bot_ws, &bot)?;
        tx.upsert_chat(&make_bot_chat("chat-std", "ws-std", "claude", None))?;

        tx.upsert_chat(&make_bot_chat(
            "chat-bot",
            "ws-bot-1",
            "claude",
            Some("bot-1"),
        ))?;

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
        tx.save_provider_with_secrets(&claude_provider(), &cipher, 100)?;
        tx.create_bot_with_home_workspace(&ws_a, &bot_a)?;
        tx.create_bot_with_home_workspace(&ws_b, &bot_b)?;

        let item_a1 = tx.create_bot_item(BotItemCreateInput {
            description: "Check retry loop".to_string(),
            done_means: "Green PR".to_string(),
            ..make_item_input(
                "item-a1",
                &bot_a.id,
                "Investigate flaky CI",
                BotItemStatus::Working,
                1_000,
            )
        })?;
        assert_eq!(item_a1.number, 1);
        assert_eq!(item_a1.version, 1);

        let item_a2 = tx.create_bot_item(make_item_input(
            "item-a2",
            &bot_a.id,
            "Release notes",
            BotItemStatus::Planned,
            1_100,
        ))?;
        assert_eq!(item_a2.number, 2);

        let item_b1 = tx.create_bot_item(make_item_input(
            "item-b1",
            &bot_b.id,
            "Other bot task",
            BotItemStatus::Working,
            1_200,
        ))?;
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
        tx.save_provider_with_secrets(&claude_provider(), &cipher, 100)?;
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
                cwd: None,
                mode: BotScriptMode::ExitCode,
            }),
            pipeline: None,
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
            let running = idx == 5;

            let run = BotAutomationRunRecord {
                id: BotAutomationRunId::from(format!("run-{idx}")),
                automation_id: due_auto.id.clone(),
                bot_id: bot.id.clone(),
                trigger_type: BotAutomationTriggerType::Scheduled,
                status: if running {
                    BotAutomationRunStatus::Running
                } else {
                    BotAutomationRunStatus::Succeeded
                },
                scheduled_for_ms: idx * 1_000,
                started_at_ms: Some(idx * 1_000 + 10),
                finished_at_ms: (!running).then_some(idx * 1_000 + 50),
                chat_id: None,
                precheck: None,
                item_runs: Vec::new(),
                script_errors: Vec::new(),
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
                pipeline: FieldPatch::Set(BotAutomationPipeline {
                    workspace_id: None,
                    cwd: Some("F:/Temp/DumpAnalysis".to_string()),
                    max_concurrent_items: 1,
                    task_timeout_secs: 1800,
                    targets: vec![BotPipelineTarget {
                        id: "neon".to_string(),
                        name: "Neon".to_string(),
                        provider_id: ProviderId::from("antigravity"),
                        model_override: Some("gemini-4-neon".to_string()),
                        thought_level_override: Some("xhigh".to_string()),
                        permission_mode: Some("auto".to_string()),
                        prompt_template: "Analyze {{item.rel_dir}}".to_string(),
                        report_path_template: Some("{{item.dir}}/neon.md".to_string()),
                    }],
                    summary: BotPipelineSummaryConfig {
                        mode: BotSummaryMode::LlmToHomeChat,
                        prompt_template: "Summarize".to_string(),
                        alert_on_script_error: true,
                    },
                }),
                next_run_at_ms: FieldPatch::Set(9_000),
                last_run_at_ms: FieldPatch::Set(5_100),
                ..BotAutomationPatch::default()
            },
            5_100,
        )?;
        assert_eq!(updated_auto.next_run_at_ms, Some(9_000));
        assert_eq!(
            updated_auto
                .pipeline
                .as_ref()
                .map(|p| p.targets[0].id.as_str()),
            Some("neon")
        );

        let patched_run = tx.update_bot_automation_run(
            &BotAutomationRunId::from("run-5"),
            BotAutomationRunPatch {
                status: Some(BotAutomationRunStatus::PartialSucceeded),
                item_runs: Some(vec![BotPipelineItemRun {
                    item_key: "win/1322465".to_string(),
                    label: Some("D3D12 crash".to_string()),
                    status: BotPipelineItemStatus::PartialSucceeded,
                    tasks: vec![BotPipelineTaskRun {
                        target_id: "neon".to_string(),
                        target_name: "Neon".to_string(),
                        provider_id: ProviderId::from("antigravity"),
                        model_override: Some("gemini-4-neon".to_string()),
                        thought_level_override: Some("xhigh".to_string()),
                        chat_id: None,
                        report_path: Some("F:/Temp/DumpAnalysis/win/1322465/neon.md".to_string()),
                        status: BotPipelineTaskStatus::Succeeded,
                        summary_text: Some("Root cause found".to_string()),
                        error_text: None,
                        started_at_ms: Some(5_010),
                        finished_at_ms: Some(5_090),
                    }],
                    summary_chat_id: None,
                    summary_text: Some("Neon found root cause".to_string()),
                    error_text: None,
                    started_at_ms: Some(5_005),
                    finished_at_ms: Some(5_100),
                }]),
                script_errors: Some(vec!["#9999 download failed".to_string()]),
                ..BotAutomationRunPatch::default()
            },
        )?;

        assert_eq!(patched_run.status, BotAutomationRunStatus::PartialSucceeded);
        assert_eq!(patched_run.item_runs.len(), 1);
        assert_eq!(patched_run.script_errors, vec!["#9999 download failed"]);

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
