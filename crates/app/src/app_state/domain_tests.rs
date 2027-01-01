use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use gpui::{AppContext, Entity, TestAppContext, WindowAppearance};
use nmd_base::id::{BotAutomationId, BotAutomationRunId, ChatId, WorkspaceId};
use nmd_bot::CreateBotInput;
use nmd_chat::host_events::{HostAttentionEvent, HostAttentionType, HostEvent};
use nmd_protocol::bot::{
    BotAutomationRecord, BotAutomationRunRecord, BotAutomationRunStatus, BotAutomationSchedule,
    BotAutomationTargetMode, BotAutomationTriggerType,
};
use nmd_protocol::chat::TurnOutcome;
use nmd_protocol::workspace::WorkspaceType;
use nmd_storage::preferences::AppPreferencesUpdate;
use nmd_storage::records::WorkspaceConfig;
use parking_lot::Mutex;
use tempfile::TempDir;

use super::{ActiveSurface, AppState, PlatformFontDefaults, SIDEBAR_MAX_WIDTH, SIDEBAR_MIN_WIDTH};
use crate::app_runtime::AppRuntime;
use crate::notifications::{DesktopNotification, DesktopNotificationType};
use crate::views::test_support::init_test_app;

fn open_store(cx: &mut TestAppContext, disk: bool) -> (TempDir, AppRuntime, Entity<AppState>) {
    init_test_app(cx);
    let dir = TempDir::new().expect("temp dir");

    let runtime = if disk {
        AppRuntime::open_at(dir.path().to_path_buf()).expect("open disk runtime")
    } else {
        AppRuntime::open_in_memory(dir.path()).expect("open in-memory runtime")
    };

    let snapshot = runtime
        .take_initial_shell_state()
        .expect("initial shell state");

    let store = cx.update(|cx| {
        let store = cx.new(|cx| {
            AppState::from_snapshot(runtime.clone(), snapshot, WindowAppearance::Light, cx)
        });
        let store_for_boot = store.downgrade();

        runtime.boot_async_runtime(cx, move |outcome, async_cx| {
            let _ = store_for_boot.update(async_cx, |store, cx| {
                store.mark_runtime_ready(outcome, cx);
            });
        });

        store
    });

    (dir, runtime, store)
}

struct NotificationTestRig {
    _dir: TempDir,
    store: Entity<AppState>,
    ws_id: WorkspaceId,
    bg_chat_id: ChatId,
    active_chat_id: ChatId,
    captured: Arc<Mutex<Vec<DesktopNotification>>>,
}

impl NotificationTestRig {
    fn new(
        cx: &mut TestAppContext,
        ws_path: &str,
        ws_name: &str,
        bg_title: &str,
        active_title: &str,
        enable_notifications: bool,
    ) -> Self {
        let (dir, _runtime, store) = open_store(cx, false);
        let captured = Arc::new(Mutex::new(Vec::<DesktopNotification>::new()));
        let sink = Arc::clone(&captured);

        let (ws_id, bg_chat_id, active_chat_id) = store.update(cx, |store, cx| {
            store.set_notification_sink_for_test(Some(Rc::new(move |note| {
                sink.lock().push(note);
            })));
            store.set_window_visible(true, cx);
            store.set_window_active(true, cx);

            if enable_notifications {
                store.update_preferences(
                    AppPreferencesUpdate {
                        notify_on_approval: Some(true),
                        notify_on_turn_complete: Some(true),
                        ..AppPreferencesUpdate::default()
                    },
                    cx,
                );
            }

            let ws = store
                .add_workspace(ws_path.to_string(), Some(ws_name.to_string()), cx)
                .expect("add workspace");
            let bg = store
                .create_chat(Some(ws.id.clone()), None, Some(bg_title.to_string()), cx)
                .expect("create bg chat");

            let active = store
                .create_chat(
                    Some(ws.id.clone()),
                    None,
                    Some(active_title.to_string()),
                    cx,
                )
                .expect("create active chat");

            (ws.id, bg.chat_id, active.chat_id)
        });

        cx.run_until_parked();

        Self {
            _dir: dir,
            store,
            ws_id,
            bg_chat_id,
            active_chat_id,
            captured,
        }
    }

    fn attention(
        &self,
        chat_id: &ChatId,
        chat_title: &str,
        ty: HostAttentionType,
        title: &str,
        body: &str,
    ) -> HostEvent {
        HostEvent::Attention(Box::new(HostAttentionEvent {
            chat_id: chat_id.clone(),
            workspace_id: self.ws_id.clone(),
            chat_title: chat_title.to_string(),
            ty,
            title: title.to_string(),
            body: body.to_string(),
            at_ms: 1,
        }))
    }

    fn settled(&self, chat_id: &ChatId, outcome: TurnOutcome) -> HostEvent {
        HostEvent::TurnSettled {
            chat_id: chat_id.clone(),
            workspace_id: self.ws_id.clone(),
            outcome,
            assistant_text: String::new(),
            correlation_id: None,
        }
    }

    fn is_unread(&self, chat_id: &ChatId, cx: &TestAppContext) -> bool {
        self.store
            .read_with(cx, |store, _| {
                store
                    .chats()
                    .iter()
                    .find(|chat| &chat.chat_id == chat_id)
                    .map(|chat| chat.activity.has_unread)
            })
            .expect("chat exists")
    }
}

#[gpui::test]
async fn onboarding_fresh_vs_existing_user_startup_load(cx: &mut TestAppContext) {
    let (_fresh_dir, _fresh_runtime, fresh_store) = open_store(cx, false);
    assert!(!fresh_store.read_with(cx, |s, _| s.onboarding_completed()));
    assert!(fresh_store.read_with(cx, |s, _| s.should_show_onboarding_on_startup()));

    // Pre-populate a workspace before loading startup state to simulate an existing user upgrading.
    let existing_dir = TempDir::new().expect("existing temp dir");
    let existing_bridge =
        AppRuntime::open_at(existing_dir.path().to_path_buf()).expect("open existing bridge");
    let ws_root = TempDir::new().expect("ws root");

    existing_bridge.upsert_workspace(&WorkspaceConfig {
        id: WorkspaceId::from("ws-legacy"),
        name: "Legacy".to_string(),
        root_path: ws_root.path().to_string_lossy().into_owned(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1,
        updated_at_ms: 1,
    });

    existing_bridge.flush_db().await;

    let reopened =
        AppRuntime::open_at(existing_dir.path().to_path_buf()).expect("reopen seeded bridge");
    let snapshot = reopened
        .take_initial_shell_state()
        .expect("load legacy shell state");

    let existing_store = cx.update(|cx| {
        cx.new(|cx| {
            AppState::from_snapshot(reopened.clone(), snapshot, WindowAppearance::Light, cx)
        })
    });

    cx.run_until_parked();

    assert!(existing_store.read_with(cx, |s, _| s.onboarding_completed()));
    assert!(!existing_store.read_with(cx, |s, _| s.should_show_onboarding_on_startup()));

    // Persisted desktop UI state should also reflect onboarding_completed = true.
    let reloaded = reopened
        .reload_shell_state_for_test()
        .await
        .expect("reload legacy bridge");

    assert!(reloaded.persisted_app_state.desktop_ui.onboarding_completed);
}

#[gpui::test]
async fn desktop_notifications_fire_for_background_approval_and_unfocused_turn_complete(
    cx: &mut TestAppContext,
) {
    let rig = NotificationTestRig::new(
        cx,
        "/tmp/notify-ws",
        "NotifyWS",
        "Background Job",
        "Foreground Chat",
        true,
    );

    // Foreground active chat in active window must stay silent.
    rig.store.update(cx, |store, cx| {
        store.handle_host_event(
            rig.attention(
                &rig.active_chat_id,
                "Foreground Chat",
                HostAttentionType::TurnFinished,
                "Foreground Chat",
                "",
            ),
            cx,
        );

        store.handle_host_event(rig.settled(&rig.active_chat_id, TurnOutcome::Completed), cx);
    });

    assert!(rig.captured.lock().is_empty());

    // Background chat waiting for approval must emit ApprovalNeeded.
    rig.store.update(cx, |store, cx| {
        store.handle_host_event(
            rig.attention(
                &rig.bg_chat_id,
                "Background Job",
                HostAttentionType::ApprovalNeeded,
                "Background Job",
                "",
            ),
            cx,
        );
    });

    {
        let notes = rig.captured.lock();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].ty, DesktopNotificationType::ApprovalNeeded);
        assert!(notes[0].body.contains("Background Job"));
    }

    // Active chat finishing while the window is unfocused must emit TurnComplete once per turn
    // (deduplicating paired Attention + TurnSettled) and mark unread.
    rig.store.update(cx, |store, cx| {
        store.set_window_active(false, cx);

        store.handle_host_event(
            rig.attention(
                &rig.active_chat_id,
                "Foreground Chat",
                HostAttentionType::TurnFinished,
                "Foreground Chat",
                "",
            ),
            cx,
        );

        store.handle_host_event(rig.settled(&rig.active_chat_id, TurnOutcome::Completed), cx);

        store.handle_host_event(
            rig.attention(
                &rig.bg_chat_id,
                "Background Job",
                HostAttentionType::TurnFinished,
                "Background Job",
                "",
            ),
            cx,
        );

        store.handle_host_event(rig.settled(&rig.bg_chat_id, TurnOutcome::Completed), cx);
    });

    {
        let notes = rig.captured.lock();
        assert_eq!(notes.len(), 3);
        assert_eq!(notes[1].ty, DesktopNotificationType::TurnComplete);
        assert!(notes[1].body.contains("Foreground Chat"));
        assert_eq!(notes[2].ty, DesktopNotificationType::TurnComplete);
        assert!(notes[2].body.contains("Background Job"));
    }

    assert!(rig.is_unread(&rig.active_chat_id, cx));
    assert!(rig.is_unread(&rig.bg_chat_id, cx));

    // Regaining window focus must immediately clear unread on the active foreground tab and
    // notify subscribers, while leaving background tabs unread until selected.
    let notify_count = Arc::new(AtomicUsize::new(0));
    let notify_counter = Arc::clone(&notify_count);
    let store_ref = rig.store.clone();

    let _sub = cx.update(|cx| {
        cx.observe(&store_ref, move |_, _| {
            notify_counter.fetch_add(1, Ordering::SeqCst);
        })
    });

    rig.store
        .update(cx, |store, cx| store.set_window_active(true, cx));
    cx.run_until_parked();
    assert!(!rig.is_unread(&rig.active_chat_id, cx));
    assert!(rig.is_unread(&rig.bg_chat_id, cx));
    assert!(notify_count.load(Ordering::SeqCst) >= 1);

    // If the window regains focus while on Feed, the workspace tab stays unread until returning to
    // the Workspace surface.
    rig.store.update(cx, |store, cx| {
        store.set_surface(ActiveSurface::Feed, cx);
        store.set_window_active(false, cx);
        store.handle_host_event(rig.settled(&rig.active_chat_id, TurnOutcome::Completed), cx);
        store.set_window_active(true, cx);
    });

    assert!(rig.is_unread(&rig.active_chat_id, cx));
    rig.store.update(cx, |store, cx| {
        store.set_surface(ActiveSurface::Workspace, cx)
    });
    assert!(!rig.is_unread(&rig.active_chat_id, cx));

    // Restoring from minimized must clear unread even if activation precedes visibility.
    rig.store.update(cx, |store, cx| {
        store.set_window_visible(false, cx);
        store.set_window_active(false, cx);
        store.handle_host_event(rig.settled(&rig.active_chat_id, TurnOutcome::Completed), cx);
        store.set_window_active(true, cx);
    });

    assert!(rig.is_unread(&rig.active_chat_id, cx));
    rig.store
        .update(cx, |store, cx| store.set_window_visible(true, cx));
    assert!(!rig.is_unread(&rig.active_chat_id, cx));
}

#[gpui::test]
async fn workspace_chat_lifecycle_persistence_and_nav_history(cx: &mut TestAppContext) {
    let (dir, runtime, store) = open_store(cx, true);

    let (ws_alpha, chat_1, chat_2, fork_task) = store.update(cx, |store, cx| {
        assert!(!store.providers().is_empty(), "default providers seeded");
        let ws_a = store
            .add_workspace("/tmp/alpha-repo".to_string(), Some("Alpha".to_string()), cx)
            .expect("add alpha workspace");
        let ws_b = store
            .add_workspace("/tmp/beta-repo".to_string(), None, cx)
            .expect("add beta workspace");
        assert_eq!(ws_b.name, "beta-repo");

        let c1 = store
            .create_chat(
                Some(ws_a.id.clone()),
                None,
                Some("First Task".to_string()),
                cx,
            )
            .expect("create chat 1");

        let c2 = store
            .create_chat(
                Some(ws_b.id.clone()),
                None,
                Some("Second Task".to_string()),
                cx,
            )
            .expect("create chat 2");

        store
            .rename_chat(&c1.chat_id, Some("Renamed Alpha Task"), cx)
            .expect("rename chat 1");
        store.ensure_chat_persisted(&c2.chat_id);
        let fork_task = store.fork_chat(&c1.chat_id, cx);

        (ws_a, c1, c2, fork_task)
    });
    let forked = fork_task.await.expect("fork chat 1");
    assert!(forked.title.contains("Renamed Alpha Task"));

    cx.run_until_parked();

    // Back/forward history navigation walks fork -> chat_2 -> chat_1 and forward again.
    store.update(cx, |store, cx| {
        assert_eq!(store.active_chat_id(), Some(&forked.chat_id));
        assert!(store.can_go_back());
        assert!(!store.can_go_forward());

        assert!(store.go_back(cx));
        assert_eq!(store.active_chat_id(), Some(&chat_2.chat_id));
        assert!(store.can_go_forward());

        assert!(store.go_back(cx));
        assert_eq!(store.active_chat_id(), Some(&chat_1.chat_id));
        assert_eq!(
            store.topbar_slice().chat_title.as_deref(),
            Some("Renamed Alpha Task")
        );
        assert_eq!(
            store.topbar_slice().workspace_name.as_deref(),
            Some("Alpha")
        );

        assert!(store.go_forward(cx));
        assert_eq!(store.active_chat_id(), Some(&chat_2.chat_id));
    });

    // Hibernate and resume roundtrip updates state and LRU membership.
    store.update(cx, |store, cx| {
        store.hibernate_chat(&chat_2.chat_id, cx);
        let active = store.active_chat().expect("active chat present");
        assert!(active.hibernated);
        assert!(!store.background_views().contains(&chat_2.chat_id));
        store.resume_chat(&chat_2.chat_id, cx);
        let resumed = store.active_chat().expect("resumed chat present");
        assert!(!resumed.hibernated);
        assert!(store.background_views().contains(&chat_2.chat_id));
    });

    // Sidebar width clamping and persistence.
    store.update(cx, |store, cx| {
        store.set_sidebar_width_live(90.0, cx);
        assert_eq!(store.sidebar_width(), SIDEBAR_MIN_WIDTH);
        store.commit_sidebar_width(900.0, cx);
        assert_eq!(store.sidebar_width(), SIDEBAR_MAX_WIDTH);
        store.commit_sidebar_width(312.0, cx);
        assert_eq!(store.sidebar_width(), 312.0);
    });

    // Delete forked chat and verify persistence on reopen.
    store.update(cx, |store, cx| {
        store.delete_chat(&forked.chat_id, cx).expect("delete fork");

        assert!(
            !store
                .chats()
                .iter()
                .any(|chat| chat.chat_id == forked.chat_id)
        );
    });

    cx.run_until_parked();
    runtime.flush_db().await;

    let reopened = AppRuntime::open_at(dir.path().to_path_buf()).expect("reopen bridge");
    let snapshot = reopened
        .take_initial_shell_state()
        .expect("reload shell state");
    assert_eq!(snapshot.workspaces.len(), 2);
    assert_eq!(snapshot.workspaces[0].id, ws_alpha.id);
    assert_eq!(snapshot.chats.len(), 2);
    assert!(snapshot.chats.iter().any(|chat| {
        chat.chat_id == chat_1.chat_id && chat.effective_title() == "Renamed Alpha Task"
    }));
    assert_eq!(snapshot.persisted_app_state.desktop_ui.sidebar_width, 312);
}

#[gpui::test]
async fn bots_disabled_by_default_and_hot_toggle_starts_stops_and_preserves_data(
    cx: &mut TestAppContext,
) {
    let (_dir, runtime, store) = open_store(cx, false);
    cx.run_until_parked();

    // Default preference is disabled and no Bot services are started on boot.
    store.read_with(cx, |store, _| {
        assert!(!store.bots_enabled());
        assert!(!store.sidebar_slice().bots_enabled);
        assert!(store.bot_catalog().bots.is_empty());
    });

    assert!(runtime.bot_service().is_none());
    assert!(runtime.automation_scheduler().is_none());

    // Create a normal workspace + chat so disabling Bots has a non-bot fallback target.
    let (_ws_alpha, normal_chat) = store.update(cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/bots-toggle-alpha".to_string(),
                Some("Alpha".to_string()),
                cx,
            )
            .expect("add alpha workspace");

        let chat = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Alpha Chat".to_string()),
                cx,
            )
            .expect("create alpha chat");

        (ws, chat)
    });

    // Enable Bots dynamically at runtime.
    store.update(cx, |store, cx| {
        assert!(store.update_preferences(
            AppPreferencesUpdate {
                bots_enabled: Some(true),
                ..AppPreferencesUpdate::default()
            },
            cx,
        ));
    });

    for _ in 0..100 {
        cx.run_until_parked();
        if runtime.bot_service().is_some() && runtime.automation_scheduler().is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }

    assert!(runtime.bot_service().is_some());
    assert!(runtime.automation_scheduler().is_some());

    // Create a Bot and select its Bot chat + open its BotPanel tab in the right sidebar.
    let provider = store.read_with(cx, |store, _| {
        store
            .providers()
            .iter()
            .find(|p| p.enabled)
            .cloned()
            .expect("enabled provider")
    });

    let (created_bot, bot_ws) = cx
        .update(|cx| {
            runtime.create_bot(
                CreateBotInput {
                    name: "Ops Bot".into(),
                    description: Some("Handles checks".into()),
                    provider_id: provider.id.clone(),
                    model_override: None,
                    thought_level_override: None,
                    permission_mode: None,
                    avatar_emoji: None,
                    avatar_color: None,
                },
                cx,
            )
        })
        .await
        .expect("create bot");

    let bot_chat = cx
        .update(|cx| {
            runtime.create_bot_chat(
                created_bot.bot.clone(),
                provider,
                Some("Ops Home".into()),
                true,
                cx,
            )
        })
        .await
        .expect("create bot chat");

    store.update(cx, |store, cx| {
        store.upsert_bot_home_workspace(bot_ws, cx);
        store.upsert_bot_chat_summary(bot_chat.clone(), true, true, cx);
        assert_eq!(store.active_chat_id(), Some(&bot_chat.chat_id));
        assert_eq!(
            store.topbar_slice().active_chat_bot_id,
            Some(created_bot.bot.id.clone())
        );
    });

    // Disable Bots dynamically at runtime: services stop, in-memory Bot state clears,
    // and selection falls back to the normal workspace chat.
    store.update(cx, |store, cx| {
        assert!(store.update_preferences(
            AppPreferencesUpdate {
                bots_enabled: Some(false),
                ..AppPreferencesUpdate::default()
            },
            cx,
        ));
    });

    for _ in 0..100 {
        cx.run_until_parked();
        if runtime.bot_service().is_none() && runtime.automation_scheduler().is_none() {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }

    assert!(runtime.bot_service().is_none());
    assert!(runtime.automation_scheduler().is_none());

    store.read_with(cx, |store, _| {
        assert!(!store.bots_enabled());
        assert!(!store.sidebar_slice().bots_enabled);
        assert!(store.bot_catalog().bots.is_empty());
        assert_eq!(store.active_chat_id(), Some(&normal_chat.chat_id));
        assert_eq!(store.topbar_slice().active_chat_bot_id, None);
        assert!(!store.has_open_chat(&bot_chat.chat_id));
    });

    // Re-enable Bots: persisted Bot & Bot chat are restored without data loss.
    store.update(cx, |store, cx| {
        assert!(store.update_preferences(
            AppPreferencesUpdate {
                bots_enabled: Some(true),
                ..AppPreferencesUpdate::default()
            },
            cx,
        ));
    });

    for _ in 0..100 {
        cx.run_until_parked();
        let restored = store.read_with(cx, |store, _| {
            store.bot_summary(&created_bot.bot.id).is_some()
                && store.has_open_chat(&bot_chat.chat_id)
        });

        if restored && runtime.bot_service().is_some() {
            break;
        }

        thread::sleep(Duration::from_millis(15));
    }

    store.read_with(cx, |store, _| {
        assert!(store.bots_enabled());
        assert!(store.bot_summary(&created_bot.bot.id).is_some());
        assert!(store.has_open_chat(&bot_chat.chat_id));
    });

    // Seed a persisted automation + run linked to `bot_chat`, then disable and re-enable Bots.
    // Re-enabling loads `automations_snapshot()` with a non-empty run chat list while
    // `AppState::start_bot_watchers` is running; this must not re-enter `AppState::update`.
    let bot_id = created_bot.bot.id.clone();
    let run_chat_id = bot_chat.chat_id.clone();
    let automation_id = BotAutomationId::from("auto-reentry-check");

    let automation = BotAutomationRecord {
        id: automation_id.clone(),
        bot_id: bot_id.clone(),
        name: "Daily Check".into(),
        prompt: "Check status".into(),
        schedule: BotAutomationSchedule::Once {
            run_at_ms: 4_000_000_000_000,
        },
        timezone: None,
        target_mode: BotAutomationTargetMode::HomeChat,
        precheck: None,
        pipeline: None,
        enabled: false,
        once: true,
        missed_run_grace_ms: 60_000,
        next_run_at_ms: None,
        last_run_at_ms: Some(1_700_000_000_000),
        created_at_ms: 1_700_000_000_000,
        updated_at_ms: 1_700_000_000_000,
    };

    let run = BotAutomationRunRecord {
        id: BotAutomationRunId::from("run-reentry-check"),
        automation_id,
        bot_id,
        trigger_type: BotAutomationTriggerType::Manual,
        status: BotAutomationRunStatus::Succeeded,
        scheduled_for_ms: 1_700_000_000_000,
        started_at_ms: Some(1_700_000_000_000),
        finished_at_ms: Some(1_700_000_001_000),
        chat_id: Some(run_chat_id.clone()),
        precheck: None,
        item_runs: Vec::new(),
        script_errors: Vec::new(),
        summary_text: None,
        error_text: None,
        created_at_ms: 1_700_000_000_000,
    };

    cx.update(|cx| {
        runtime.call_runtime(cx, move |rt| async move {
            rt.db()
                .write(move |db| {
                    db.upsert_bot_automation(&automation)?;
                    db.create_bot_automation_run(&run, 20)?;
                    Ok(())
                })
                .await
        })
    })
    .await
    .expect("seed automation run");

    store.update(cx, |store, cx| {
        assert!(store.update_preferences(
            AppPreferencesUpdate {
                bots_enabled: Some(false),
                ..AppPreferencesUpdate::default()
            },
            cx,
        ));
    });

    for _ in 0..100 {
        cx.run_until_parked();
        if runtime.bot_service().is_none() && runtime.automation_scheduler().is_none() {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }

    assert!(runtime.bot_service().is_none());

    store.update(cx, |store, cx| {
        assert!(store.update_preferences(
            AppPreferencesUpdate {
                bots_enabled: Some(true),
                ..AppPreferencesUpdate::default()
            },
            cx,
        ));
    });

    for _ in 0..100 {
        cx.run_until_parked();

        let restored = store.read_with(cx, |store, cx| {
            store.has_open_chat(&run_chat_id)
                && !store
                    .bot_automations_store()
                    .read(cx)
                    .snapshot()
                    .recent_runs
                    .is_empty()
        });

        if restored && runtime.bot_service().is_some() {
            break;
        }

        thread::sleep(Duration::from_millis(15));
    }

    store.read_with(cx, |store, cx| {
        assert!(store.bots_enabled());
        assert!(store.has_open_chat(&run_chat_id));
        assert!(
            store
                .bot_automations_store()
                .read(cx)
                .snapshot()
                .recent_runs
                .iter()
                .any(|entry| entry.chat_id.as_ref() == Some(&run_chat_id))
        );
    });

    runtime.shutdown().await;
}

#[gpui::test]
async fn resolved_platform_font_defaults_ignore_system_font_catalog_updates(
    cx: &mut TestAppContext,
) {
    let (_dir, runtime, store) = open_store(cx, false);

    cx.update(|cx| {
        cx.set_global(PlatformFontDefaults {
            default_ui_font_family: "Segoe UI Variable Text".into(),
            default_mono_font_family: "Cascadia Mono".into(),
            windows_caption_font: Some("Segoe Fluent Icons"),
            resolved: true,
            ..PlatformFontDefaults::default()
        });
    });

    cx.run_until_parked();

    let rev_before = store.read_with(cx, |s, _| {
        assert_eq!(
            s.default_ui_font_family().as_ref(),
            "Segoe UI Variable Text"
        );
        assert_eq!(s.default_mono_font_family().as_ref(), "Cascadia Mono");
        s.settings_revision()
    });

    // Simulate SystemFontCatalogStore finishing with WWS/subset names missing the probed defaults.
    cx.update(|cx| {
        nmd_ui::set_system_font_catalog(vec!["Segoe UI".into(), "Consolas".into()], cx);
    });
    cx.run_until_parked();

    store.read_with(cx, |s, _| {
        assert_eq!(
            s.default_ui_font_family().as_ref(),
            "Segoe UI Variable Text",
            "resolved PlatformFontDefaults must not be downgraded by SystemFontCatalogStore"
        );
        assert_eq!(
            s.default_mono_font_family().as_ref(),
            "Cascadia Mono",
            "resolved PlatformFontDefaults must not be downgraded by SystemFontCatalogStore"
        );
        assert_eq!(
            s.settings_revision(),
            rev_before,
            "ignoring SystemFontCatalogStore when PlatformFontDefaults is resolved must not bump settings_revision"
        );
    });

    runtime.shutdown().await;
}

#[gpui::test]
async fn remote_peers_store_isolates_target_switching_from_app_state_revisions(
    cx: &mut TestAppContext,
) {
    use nmd_base::id::{ChatId, DeviceId};

    use crate::app_state::HostTarget;

    let (_dir, runtime, store) = open_store(cx, false);
    cx.run_until_parked();

    let (data_rev_before, settings_rev_before, remote_peers) = store.read_with(cx, |s, _| {
        (
            s.data_revision(),
            s.settings_revision(),
            s.remote_peers_store().clone(),
        )
    });

    let peer_id = DeviceId::from("0123456789abcdef");

    let rp_rev_0 = remote_peers.read_with(cx, |rp, _| {
        assert_eq!(rp.active_target(), &HostTarget::Local);
        assert_eq!(rp.selected_remote_chat(), None);
        rp.revision()
    });

    let changed = remote_peers.update(cx, |rp, cx| {
        rp.set_active_target(HostTarget::Remote(peer_id.clone()), cx)
    });
    assert!(changed);

    // No-op switch must not bump revision again.
    let rp_rev_1 = remote_peers.read_with(cx, |rp, _| rp.revision());
    assert!(rp_rev_1 > rp_rev_0);
    let noop = remote_peers.update(cx, |rp, cx| {
        rp.set_active_target(HostTarget::Remote(peer_id.clone()), cx)
    });
    assert!(!noop);
    assert_eq!(remote_peers.read_with(cx, |rp, _| rp.revision()), rp_rev_1);

    let chat_id = ChatId::from("remote-chat-1");
    let chat_changed = remote_peers.update(cx, |rp, cx| {
        rp.select_remote_chat(peer_id.clone(), chat_id.clone(), cx)
    });
    assert!(chat_changed);
    assert_eq!(
        remote_peers.read_with(cx, |rp, _| rp.selected_remote_chat().cloned()),
        Some((peer_id.clone(), chat_id.clone()))
    );

    let chat_noop = remote_peers.update(cx, |rp, cx| {
        rp.select_remote_chat(peer_id.clone(), chat_id.clone(), cx)
    });
    assert!(!chat_noop);

    // AppState core revisions must remain completely untouched by remote peer UI state changes.
    store.read_with(cx, |s, _| {
        assert_eq!(s.data_revision(), data_rev_before);
        assert_eq!(s.settings_revision(), settings_rev_before);
    });

    runtime.shutdown().await;
}
