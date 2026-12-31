use std::path::Path;
use std::sync::Arc;

use gpui::{TestAppContext, VisualTestContext};
use nmd_base::id::{
    BotAutomationId, BotAutomationRunId, BotId, ChatId, ProviderId, TranscriptItemId, WorkspaceId,
};
use nmd_protocol::bot::{
    BotAutomationPipeline, BotAutomationRecord, BotAutomationRunRecord, BotAutomationRunStatus,
    BotAutomationSchedule, BotAutomationTargetMode, BotAutomationTriggerType,
    BotAutomationsSnapshot, BotCatalogSnapshot, BotPipelineSummaryConfig, BotPipelineTarget,
    BotRecord, BotSessionMeta, BotSessionMode, BotSummary, BotSummaryMode,
};
use nmd_protocol::chat::{ChatBackendMeta, ChatDelta, ChatPhase, ViewOp};
use nmd_protocol::fixtures::{ChatSnapshotBuilder, assistant_msg_at, user_msg_at};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::WorkspaceType;
use nmd_storage::preferences::AppPreferencesUpdate;
use nmd_storage::records::WorkspaceConfig;
use serde_json::json;

use super::super::test_support::{AppTestHarness, debug_bounds_of, test_chat_record};

#[gpui::test]
async fn streaming_append_text_isolates_topbar_sidebar_composer_and_status_bar(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);

    let (_, chat) = h.create_workspace_and_chat(
        Path::new("/tmp/stream-repo"),
        Some("Stream"),
        None,
        Some("Live Stream"),
    );

    let chat_view = h.active_chat_view();

    let snapshot = ChatSnapshotBuilder::new(chat.chat_id.clone())
        .revision(1)
        .phase(ChatPhase::Prompting)
        .title("Live Stream")
        .slots(|s| s.active_turn_started_at_ms = Some(1000))
        .items(vec![
            user_msg_at("u-1", 1, "Stream tokens", 1000),
            assistant_msg_at("a-1", 1, "Starting", true, 1100),
        ])
        .build();
    chat_view.update(h.visual_cx, |pane, cx| pane.apply_snapshot(snapshot, cx));
    h.park();

    let view = h.view.clone();

    let read_counts = |vcx: &mut VisualTestContext| {
        view.read_with(vcx, |v, cx| {
            let ws = v.workspace_view().read(cx);

            (
                v.topbar_render_count(cx),
                v.sidebar_render_count(cx),
                ws.composer_view().read(cx).render_count(),
                ws.status_bar().read(cx).render_count(),
                chat_view.read(cx).render_count(),
            )
        })
    };

    let (topbar_before, sidebar_before, composer_before, status_before, chat_before) =
        read_counts(h.visual_cx);

    for rev in 2..=6 {
        chat_view.update(h.visual_cx, |pane, cx| {
            pane.apply_deltas_batch(
                &[ChatDelta {
                    chat_id: chat.chat_id.clone(),
                    from_revision: rev - 1,
                    to_revision: rev,
                    ops: vec![ViewOp::AppendText {
                        item_id: TranscriptItemId::from("a-1"),
                        delta: format!(" chunk-{rev}"),
                    }],
                }],
                cx,
            );
        });

        h.park();
    }

    let (topbar_after, sidebar_after, composer_after, status_after, chat_after) =
        read_counts(h.visual_cx);

    assert_eq!(
        topbar_after, topbar_before,
        "TopbarView must not redraw during append_text"
    );
    assert_eq!(
        sidebar_after, sidebar_before,
        "SidebarView must not redraw during append_text"
    );
    assert_eq!(
        composer_after, composer_before,
        "ComposerView must not redraw during append_text"
    );
    assert_eq!(
        status_after, status_before,
        "StatusBar must not redraw during append_text"
    );
    assert!(
        chat_after > chat_before,
        "ChatView should render streamed chunks"
    );
}

#[gpui::test]
async fn sidebar_hides_bots_section_by_default_and_toggles_with_preference(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);
    h.park();

    assert!(
        debug_bounds_of(h.visual_cx, "sidebar-bots-header").is_none(),
        "Bots section must be hidden in the sidebar while bots_enabled is false"
    );

    h.store().update(h.visual_cx, |store, cx| {
        store.update_preferences(
            AppPreferencesUpdate {
                bots_enabled: Some(true),
                ..AppPreferencesUpdate::default()
            },
            cx,
        );
    });

    h.park();

    assert!(
        debug_bounds_of(h.visual_cx, "sidebar-bots-header").is_some(),
        "Bots section must appear in the sidebar once bots_enabled is enabled"
    );

    h.store().update(h.visual_cx, |store, cx| {
        store.update_preferences(
            AppPreferencesUpdate {
                bots_enabled: Some(false),
                ..AppPreferencesUpdate::default()
            },
            cx,
        );
    });

    h.park();

    assert!(
        debug_bounds_of(h.visual_cx, "sidebar-bots-header").is_none(),
        "Bots section must disappear again when bots_enabled is turned off"
    );
}

#[gpui::test]
async fn sidebar_bot_row_opens_bot_page_without_subitems_and_bot_dialogs_render_cleanly(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);
    let bot_id = BotId::from("bot-ui-1");
    let bot_ws_id = WorkspaceId::from("ws-bot-ui-1");
    let home_chat_id = ChatId::from("chat-bot-home-1");
    let run_chat_id = ChatId::from("chat-bot-run-1");

    h.store().update(h.visual_cx, |store, cx| {
        store.update_preferences(
            AppPreferencesUpdate {
                bots_enabled: Some(true),
                ..AppPreferencesUpdate::default()
            },
            cx,
        );

        let provider_id = store
            .providers()
            .first()
            .map(|p| p.id.clone())
            .unwrap_or_else(|| ProviderId::from("claude"));

        store.upsert_bot_home_workspace(
            WorkspaceConfig {
                id: bot_ws_id.clone(),
                name: "Ops Bot".to_string(),
                root_path: "/tmp/ops-bot-home".to_string(),
                additional_dirs: Vec::new(),
                trust_policy: None,
                default_provider_id: Some(provider_id.clone()),
                workspace_type: WorkspaceType::BotHome,
                bot_id: Some(bot_id.clone()),
                temporary: false,
                pinned: false,
                created_at_ms: 1_000,
                updated_at_ms: 1_000,
            },
            cx,
        );

        let make_bot_chat = |chat_id: &ChatId, title: &str, is_home: bool| {
            let mut record = test_chat_record(
                chat_id.as_str(),
                &bot_ws_id,
                ProviderType::Claude,
                "/tmp/ops-bot-home",
                title,
                1_000,
            );
            record.provider_id = Some(provider_id.clone());

            record.backend_meta = ChatBackendMeta {
                bot_session: Some(BotSessionMeta {
                    bot_id: bot_id.clone(),
                    mode: BotSessionMode::Normal,
                    is_home_chat: is_home,
                    is_worker_session: false,
                    automation_id: None,
                    automation_run_id: None,
                }),
                ..ChatBackendMeta::default()
            };

            record
        };

        store.upsert_bot_chat_summary(make_bot_chat(&home_chat_id, "Home", true), false, false, cx);

        store.upsert_bot_chat_summary(
            make_bot_chat(&run_chat_id, "Nightly Check", false),
            false,
            false,
            cx,
        );

        store.apply_bot_catalog(
            Arc::new(BotCatalogSnapshot {
                bots: vec![BotSummary {
                    bot: BotRecord {
                        id: bot_id.clone(),
                        name: "Ops Bot".to_string(),
                        slug: "ops-bot".to_string(),
                        workspace_id: bot_ws_id.clone(),
                        provider_id,
                        model_override: None,
                        thought_level_override: None,
                        permission_mode: None,
                        avatar_emoji: Some("🤖".to_string()),
                        avatar_color: None,
                        home_chat_id: Some(home_chat_id.clone()),
                        first_run: false,
                        paused: false,
                        sort_order: 0,
                        config: json!({}),
                        created_at_ms: 1_000,
                        updated_at_ms: 1_000,
                    },
                    specialty_preview: None,
                    needs_you_count: 0,
                    active_run_count: 0,
                }],
            }),
            cx,
        );
    });

    h.park();

    assert!(
        debug_bounds_of(h.visual_cx, "sidebar-bot-row:bot-ui-1").is_some(),
        "Bot row should be rendered in the sidebar"
    );
    assert!(
        debug_bounds_of(h.visual_cx, "sidebar-bot-expand:bot-ui-1").is_none(),
        "Bot row must not render an expand chevron"
    );
    assert!(
        debug_bounds_of(h.visual_cx, "bot-add-chat:bot-ui-1").is_none(),
        "Bot row must not render a '+' new-chat button"
    );
    assert!(
        debug_bounds_of(h.visual_cx, "sidebar-bot-chat:chat-bot-home-1").is_none()
            && debug_bounds_of(h.visual_cx, "sidebar-bot-chat:chat-bot-run-1").is_none(),
        "Bot chats must not render as sidebar sub-items"
    );

    // Click the Bot row -> opens Home chat and right-side Bot panel.
    h.click("sidebar-bot-row:bot-ui-1");
    h.park();

    let (active_chat, has_bot_panel) = h.store().read_with(h.visual_cx, |store, _cx| {
        let active = store.active_chat_id().cloned();
        let panel_has_bot = active.as_ref().is_some_and(|chat_id| {
            store.right_panel_state(chat_id).active_bot_panel_id() == Some(&bot_id)
        });
        (active, panel_has_bot)
    });
    assert_eq!(active_chat.as_ref(), Some(&home_chat_id));
    assert!(
        has_bot_panel,
        "Clicking a sidebar Bot row should open the right-side Bot panel"
    );

    // Seed a non-empty pipeline automation + 3 consecutive skipped runs to exercise
    // non-empty edit dialogs, model option caching, and consecutive-skip grouping.
    let provider_id = h.store().read_with(h.visual_cx, |store, _cx| {
        store
            .providers()
            .first()
            .map(|p| p.id.clone())
            .unwrap_or_else(|| ProviderId::from("claude"))
    });

    let auto_id = BotAutomationId::from("auto-ui-1");

    let automation = BotAutomationRecord {
        id: auto_id.clone(),
        bot_id: bot_id.clone(),
        name: "Nightly Pipeline".to_string(),
        prompt: String::new(),
        schedule: BotAutomationSchedule::Daily { hour: 9, minute: 0 },
        timezone: None,
        target_mode: BotAutomationTargetMode::HomeChat,
        precheck: None,
        pipeline: Some(BotAutomationPipeline {
            workspace_id: None,
            cwd: None,
            max_concurrent_items: 1,
            task_timeout_secs: 600,
            targets: vec![BotPipelineTarget {
                id: "review".to_string(),
                name: "Reviewer".to_string(),
                provider_id,
                model_override: Some("claude-sonnet-4-5".to_string()),
                thought_level_override: Some("high".to_string()),
                permission_mode: None,
                prompt_template: "Review {{item.key}}".to_string(),
                report_path_template: None,
            }],
            summary: BotPipelineSummaryConfig {
                mode: BotSummaryMode::LlmToHomeChat,
                prompt_template: String::new(),
                alert_on_script_error: true,
            },
        }),
        enabled: true,
        once: false,
        missed_run_grace_ms: 1_800_000,
        next_run_at_ms: Some(5_000),
        last_run_at_ms: Some(3_000),
        created_at_ms: 1_000,
        updated_at_ms: 3_000,
    };

    let make_skip_run = |id: &str, ts: u64| BotAutomationRunRecord {
        id: BotAutomationRunId::from(id),
        automation_id: auto_id.clone(),
        bot_id: bot_id.clone(),
        trigger_type: BotAutomationTriggerType::Scheduled,
        status: BotAutomationRunStatus::SkippedPrecheck,
        scheduled_for_ms: ts,
        started_at_ms: Some(ts),
        finished_at_ms: Some(ts + 50),
        chat_id: None,
        precheck: None,
        item_runs: Vec::new(),
        script_errors: Vec::new(),
        summary_text: None,
        error_text: None,
        created_at_ms: ts,
    };

    let automations_store = h.store().read_with(h.visual_cx, |store, _cx| {
        store.bot_automations_store().clone()
    });

    automations_store.update(h.visual_cx, |s, cx| {
        s.apply_snapshot(
            Arc::new(BotAutomationsSnapshot {
                automations: vec![automation.clone()],
                recent_runs: vec![
                    make_skip_run("run-skip-3", 3_000),
                    make_skip_run("run-skip-2", 2_000),
                    make_skip_run("run-skip-1", 1_000),
                ],
            }),
            cx,
        );
    });

    h.park();

    // Open standalone BotAutomationFormDialog (edit non-empty pipeline + create)
    // and BotFormDialog (edit existing bot + create) to verify deferred model loading
    // and zero entity re-entrancy.
    let overlays = h.overlays();
    overlays.update(h.visual_cx, |ov, cx| {
        ov.open_edit_bot_automation(bot_id.clone(), automation, cx);
    });
    h.park();
    overlays.update(h.visual_cx, |ov, cx| {
        ov.open_create_bot_automation(bot_id.clone(), cx);
    });

    h.park();
    overlays.update(h.visual_cx, |ov, cx| {
        ov.open_edit_bot(bot_id.clone(), cx);
    });
    h.park();
    overlays.update(h.visual_cx, |ov, cx| {
        ov.open_create_bot(cx);
    });

    h.park();
    overlays.update(h.visual_cx, |ov, cx| {
        ov.dismiss_dialogs(cx);
    });
    h.park();
}
