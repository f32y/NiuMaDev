use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use gpui::{AppContext, Entity, TestAppContext, WindowAppearance};
use nmd_base::id::{ChatId, ProviderId, WorkspaceId};
use nmd_chat::host_events::{HostAttentionEvent, HostAttentionType, HostEvent};
use nmd_i18n::{ActiveLocale, ResolvedLocale};
use nmd_protocol::chat::{ChatPhase, TurnOutcome};
use nmd_protocol::workspace::WorkspaceType;
use nmd_storage::preferences::{AppPreferencesPatch, LocalePreference};
use nmd_storage::records::{ChatRecord, WorkspaceConfig};
use parking_lot::Mutex;
use tempfile::TempDir;

use super::{
    ActiveSurface, AppState, ChatActivitySummary, SIDEBAR_MAX_WIDTH, SIDEBAR_MIN_WIDTH,
    WorkspaceTabRef, detect_os_system_locale, parse_locale_tag,
};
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

    let hydrated = runtime.hydrate_initial_state().expect("hydrate state");

    let store = cx.update(|cx| {
        let store =
            cx.new(|cx| AppState::hydrate(runtime.clone(), hydrated, WindowAppearance::Light, cx));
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
                store.patch_preferences(
                    AppPreferencesPatch {
                        notify_on_approval: Some(true),
                        notify_on_turn_complete: Some(true),
                        ..AppPreferencesPatch::default()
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
async fn onboarding_fresh_vs_existing_user_hydration(cx: &mut TestAppContext) {
    let (_fresh_dir, _fresh_runtime, fresh_store) = open_store(cx, false);
    assert!(!fresh_store.read_with(cx, |s, _| s.onboarding_completed()));
    assert!(fresh_store.read_with(cx, |s, _| s.should_show_onboarding_on_startup()));

    // Pre-populate a workspace before hydrating to simulate an existing user upgrading.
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
    let hydrated = reopened.hydrate_initial_state().expect("hydrate legacy");
    let existing_store = cx.update(|cx| {
        cx.new(|cx| AppState::hydrate(reopened.clone(), hydrated, WindowAppearance::Light, cx))
    });
    cx.run_until_parked();

    assert!(existing_store.read_with(cx, |s, _| s.onboarding_completed()));
    assert!(!existing_store.read_with(cx, |s, _| s.should_show_onboarding_on_startup()));

    // Persisted desktop UI state should also reflect onboarding_completed = true.
    let hydrated_again = reopened
        .rehydrate_state_for_test()
        .await
        .expect("re-hydrate legacy bridge");

    assert!(
        hydrated_again
            .persisted_app_state
            .desktop_ui
            .onboarding_completed
    );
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
async fn desktop_notifications_toggle_harness_output_preview_detail(cx: &mut TestAppContext) {
    let rig = NotificationTestRig::new(
        cx,
        "/tmp/notify-preview-ws",
        "PreviewWS",
        "Refactor Task",
        "Foreground",
        true,
    );

    assert!(
        rig.store
            .read_with(cx, |s, _| s.preferences().notify_show_output_preview),
        "notify_show_output_preview must default to true"
    );

    // With notify_show_output_preview enabled (default), notifications show Harness output details.
    rig.store.update(cx, |store, cx| {
        store.sync_chat_activity(
            &rig.bg_chat_id,
            ChatActivitySummary {
                latest_preview: Some("OK, all checks passed.".to_string()),
                pending_blocker_title: Some("Run cargo test".to_string()),
                ..ChatActivitySummary::default()
            },
            cx,
        );

        store.handle_host_event(
            rig.attention(
                &rig.bg_chat_id,
                "Refactor Task",
                HostAttentionType::ApprovalNeeded,
                "Refactor Task",
                "Run cargo test",
            ),
            cx,
        );

        store.handle_host_event(
            rig.attention(
                &rig.bg_chat_id,
                "Refactor Task",
                HostAttentionType::TurnFinished,
                "Refactor Task",
                "OK, all checks passed.",
            ),
            cx,
        );
    });

    {
        let notes = rig.captured.lock();
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].ty, DesktopNotificationType::ApprovalNeeded);
        assert!(notes[0].title.contains("Refactor Task"));
        assert_eq!(notes[0].body, "Run cargo test");
        assert_eq!(notes[1].ty, DesktopNotificationType::TurnComplete);
        assert!(notes[1].title.contains("Refactor Task"));
        assert_eq!(notes[1].body, "OK, all checks passed.");
    }

    rig.captured.lock().clear();

    // Disabling notify_show_output_preview hides Harness output and uses generic localized text.
    rig.store.update(cx, |store, cx| {
        store.patch_preferences(
            AppPreferencesPatch {
                notify_show_output_preview: Some(false),
                ..AppPreferencesPatch::default()
            },
            cx,
        );

        store.handle_host_event(
            rig.attention(
                &rig.bg_chat_id,
                "Refactor Task",
                HostAttentionType::ApprovalNeeded,
                "Refactor Task",
                "Run cargo test",
            ),
            cx,
        );

        store.handle_host_event(
            rig.attention(
                &rig.bg_chat_id,
                "Refactor Task",
                HostAttentionType::TurnFinished,
                "Refactor Task",
                "OK, all checks passed.",
            ),
            cx,
        );
    });

    {
        let notes = rig.captured.lock();
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].ty, DesktopNotificationType::ApprovalNeeded);
        assert!(!notes[0].body.contains("Run cargo test"));
        assert!(notes[0].body.contains("Refactor Task"));
        assert_eq!(notes[1].ty, DesktopNotificationType::TurnComplete);
        assert!(!notes[1].body.contains("OK, all checks passed."));
        assert!(notes[1].body.contains("Refactor Task"));
    }
}

#[gpui::test]
async fn background_subagent_approval_notification_includes_subagent_label_prefix(
    cx: &mut TestAppContext,
) {
    let rig = NotificationTestRig::new(
        cx,
        "/tmp/notif-subagent",
        "Repo",
        "Background Chat",
        "Foreground Chat",
        false,
    );

    rig.store.update(cx, |store, cx| {
        store.update_chat_phase_with_approval_subagent(
            &rig.bg_chat_id,
            ChatPhase::AwaitingPermission,
            Some("Codebase Explorer"),
            cx,
        );

        store.handle_host_event(
            rig.attention(
                &rig.bg_chat_id,
                "Background Chat",
                HostAttentionType::ApprovalNeeded,
                "Background Chat · Approval needed",
                "Run grep",
            ),
            cx,
        );
    });

    let notes = rig.captured.lock().clone();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].ty, DesktopNotificationType::ApprovalNeeded);
    assert!(
        notes[0].body.starts_with("[Codebase Explorer] "),
        "subagent approval notification body must include [subagent_label] prefix, got: {}",
        notes[0].body
    );
}

#[gpui::test]
async fn background_harness_error_marks_unread_and_clears_when_viewed(cx: &mut TestAppContext) {
    let rig = NotificationTestRig::new(
        cx,
        "/tmp/error-unread-ws",
        "ErrorUnreadWS",
        "Background Chat",
        "Foreground Chat",
        false,
    );

    let emit_failed = |chat_id: &ChatId, title: &str| {
        rig.attention(
            chat_id,
            title,
            HostAttentionType::TurnFailed,
            &format!("{title} · Failed"),
            "Harness error",
        )
    };

    // Foreground error while viewing the active tab stays read.
    rig.store.update(cx, |store, cx| {
        store.handle_host_event(emit_failed(&rig.active_chat_id, "Foreground Chat"), cx);
    });
    assert!(!rig.is_unread(&rig.active_chat_id, cx));

    // Background chat error marks unread (blue dot) and clears when selected.
    rig.store.update(cx, |store, cx| {
        store.handle_host_event(emit_failed(&rig.bg_chat_id, "Background Chat"), cx);
    });
    assert!(rig.is_unread(&rig.bg_chat_id, cx));
    rig.store
        .update(cx, |store, cx| store.select_chat(&rig.bg_chat_id, cx));
    assert!(!rig.is_unread(&rig.bg_chat_id, cx));

    // Error during startup on a background tab also marks unread.
    rig.store.update(cx, |store, cx| {
        store.handle_host_event(emit_failed(&rig.active_chat_id, "Foreground Chat"), cx);
    });
    assert!(rig.is_unread(&rig.active_chat_id, cx));

    // Unfocused foreground tab error marks unread and clears on window focus.
    rig.store.update(cx, |store, cx| {
        store.set_window_active(false, cx);
        store.handle_host_event(emit_failed(&rig.bg_chat_id, "Background Chat"), cx);
    });
    assert!(rig.is_unread(&rig.bg_chat_id, cx));
    rig.store
        .update(cx, |store, cx| store.set_window_active(true, cx));
    assert!(!rig.is_unread(&rig.bg_chat_id, cx));
}

#[test]
fn parse_locale_tag_resolves_zh_en_and_fallbacks() {
    for (tag, expected) in [
        ("zh-CN", ResolvedLocale::ZhCn),
        ("zh_Hans_CN.UTF-8", ResolvedLocale::ZhCn),
        ("zh-TW", ResolvedLocale::ZhCn),
        ("zh", ResolvedLocale::ZhCn),
        ("en-US", ResolvedLocale::En),
        ("en_GB.UTF-8", ResolvedLocale::En),
        ("ja-JP", ResolvedLocale::En),
        ("", ResolvedLocale::En),
    ] {
        assert_eq!(parse_locale_tag(tag), expected, "tag={tag}");
    }

    let _os_locale = detect_os_system_locale();
}

#[gpui::test]
async fn system_locale_detection_and_three_way_selector_roundtrip(cx: &mut TestAppContext) {
    let (_dir, _runtime, store) = open_store(cx, false);

    store.update(cx, |s, cx| {
        s.set_system_locale_for_test(ResolvedLocale::ZhCn, cx);
    });
    cx.run_until_parked();
    assert_eq!(cx.update(|cx| cx.ui_locale()), ResolvedLocale::ZhCn);

    for (pref, expected) in [
        (LocalePreference::En, ResolvedLocale::En),
        (LocalePreference::System, ResolvedLocale::ZhCn),
    ] {
        store.update(cx, |s, cx| {
            s.update_prefs(|p| p.locale = Some(pref), cx);
        });
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.ui_locale()), expected);
    }
}

#[gpui::test]
async fn settings_providers_enable_guard_default_reassignment_reset_and_delete(
    cx: &mut TestAppContext,
) {
    let (_dir, _runtime, store) = open_store(cx, false);

    // Disabling the current default provider automatically reassigns default_provider_id.
    let initial_default = store.read_with(cx, |s, _| s.default_provider_id().clone());

    store
        .update(cx, |s, cx| {
            s.set_provider_enabled(&initial_default, false, cx)
        })
        .await
        .expect("disable default when others are enabled");

    let reassigned = store.read_with(cx, |s, _| s.default_provider_id().clone());
    assert_ne!(reassigned, initial_default);

    // Disable remaining built-ins until only one remains enabled.
    let mut enabled_remaining: Vec<ProviderId> = store.read_with(cx, |s, _| {
        s.providers()
            .iter()
            .filter(|p| p.id != initial_default)
            .map(|p| p.id.clone())
            .collect()
    });
    let last_enabled = enabled_remaining.pop().expect("at least one remaining");

    for id in enabled_remaining {
        store
            .update(cx, |s, cx| s.set_provider_enabled(&id, false, cx))
            .await
            .expect("disable secondary provider");
    }

    // Disabling the final enabled provider must be rejected.
    let disable_last_err = store
        .update(cx, |s, cx| s.set_provider_enabled(&last_enabled, false, cx))
        .await;
    assert!(
        disable_last_err.is_err(),
        "must not disable the last enabled provider"
    );

    // Built-in providers cannot be deleted, but can be reset to defaults.
    let claude_id = ProviderId::from("claude");

    assert!(
        store
            .update(cx, |s, cx| s.delete_provider(&claude_id, cx))
            .is_err()
    );

    let mut modified_claude = store.read_with(cx, |s, _| {
        s.provider_by_id(&claude_id).cloned().expect("claude")
    });
    modified_claude.name = "Custom Claude".to_string();
    modified_claude.enabled = true;
    store
        .update(cx, |s, cx| s.save_provider(modified_claude, cx))
        .await
        .expect("save modified");

    let restored = store.update(cx, |s, cx| {
        s.reset_builtin_provider(&claude_id, cx)
            .expect("reset built-in")
    });
    assert_eq!(restored.name, "Claude Code");
    assert!(restored.enabled);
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
    let hydrated = reopened.hydrate_initial_state().expect("rehydrate state");
    assert_eq!(hydrated.workspaces.len(), 2);
    assert_eq!(hydrated.workspaces[0].id, ws_alpha.id);
    assert_eq!(hydrated.chats.len(), 2);
    assert!(hydrated.chats.iter().any(|chat| {
        chat.chat_id == chat_1.chat_id && chat.effective_title() == "Renamed Alpha Task"
    }));
    assert_eq!(hydrated.persisted_app_state.desktop_ui.sidebar_width, 312);
}

#[gpui::test]
async fn sidebar_workspace_and_chat_reorder_persists_across_rehydration(cx: &mut TestAppContext) {
    let (_dir, runtime, store) = open_store(cx, false);

    let (ws_1, ws_2, chat_1, chat_2, chat_3) = store.update(cx, |store, cx| {
        let ws_1 = store
            .add_workspace(
                "/tmp/niumadev-order-1".to_string(),
                Some("One".to_string()),
                cx,
            )
            .expect("add ws_1");

        let ws_2 = store
            .add_workspace(
                "/tmp/niumadev-order-2".to_string(),
                Some("Two".to_string()),
                cx,
            )
            .expect("add ws_2");

        let chat_1 = store
            .create_chat(Some(ws_1.id.clone()), None, Some("First".to_string()), cx)
            .expect("chat_1");
        let chat_2 = store
            .create_chat(Some(ws_1.id.clone()), None, Some("Second".to_string()), cx)
            .expect("chat_2");
        let chat_3 = store
            .create_chat(Some(ws_1.id.clone()), None, Some("Third".to_string()), cx)
            .expect("chat_3");
        store.ensure_chat_persisted(&chat_1.chat_id);
        store.ensure_chat_persisted(&chat_2.chat_id);
        store.ensure_chat_persisted(&chat_3.chat_id);

        // Initial order in ws_1 is creation order (append-to-tail): [chat_1, chat_2, chat_3].
        assert_eq!(
            store.workspace_tabs(&ws_1.id),
            vec![
                WorkspaceTabRef::Chat(chat_1.chat_id.clone()),
                WorkspaceTabRef::Chat(chat_2.chat_id.clone()),
                WorkspaceTabRef::Chat(chat_3.chat_id.clone()),
            ]
        );

        store
            .reorder_workspace(&ws_2.id, &ws_1.id, cx)
            .expect("reorder workspaces");
        store.reorder_chat_in_workspace(&ws_1.id, &chat_1.chat_id, &chat_3.chat_id, cx);

        (ws_1, ws_2, chat_1, chat_2, chat_3)
    });

    cx.run_until_parked();

    let expected_ws = vec![ws_2.id.clone(), ws_1.id.clone()];

    let expected_chats = vec![
        chat_2.chat_id.clone(),
        chat_3.chat_id.clone(),
        chat_1.chat_id.clone(),
    ];

    let assert_orders = |s: &AppState| {
        let ws_ids: Vec<WorkspaceId> = s.workspaces().iter().map(|w| w.id.clone()).collect();

        let ws1_chat_ids: Vec<ChatId> = s
            .chats()
            .iter()
            .filter(|c| c.workspace_id == ws_1.id)
            .map(|c| c.chat_id.clone())
            .collect();

        assert_eq!(ws_ids, expected_ws);
        assert_eq!(ws1_chat_ids, expected_chats);
    };

    store.read_with(cx, |store, _| assert_orders(store));

    let hydrated = runtime
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate shell state");
    let rehydrated_store = cx.update(|cx| {
        cx.new(|cx| AppState::hydrate(runtime.clone(), hydrated, WindowAppearance::Light, cx))
    });
    rehydrated_store.read_with(cx, |store, _| assert_orders(store));
}

#[gpui::test]
async fn new_workspace_tabs_append_to_tail_across_tab_types_and_missing_saved_order(
    cx: &mut TestAppContext,
) {
    let (_dir, runtime, store) = open_store(cx, false);

    let (ws_id, expected_tabs) = store.update(cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/niumadev-tail-tabs".to_string(),
                Some("Tail".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat_1 = store
            .create_chat(Some(ws.id.clone()), None, Some("Chat 1".to_string()), cx)
            .expect("chat_1");
        let chat_2 = store
            .create_chat(Some(ws.id.clone()), None, Some("Chat 2".to_string()), cx)
            .expect("chat_2");
        let term_1 = store
            .create_terminal_tab(Some(ws.id.clone()), None, None, cx)
            .expect("term_1");
        let chat_3 = store
            .create_chat(Some(ws.id.clone()), None, Some("Chat 3".to_string()), cx)
            .expect("chat_3");

        assert_eq!(
            store.workspace_tabs(&ws.id),
            vec![
                WorkspaceTabRef::Chat(chat_1.chat_id.clone()),
                WorkspaceTabRef::Chat(chat_2.chat_id.clone()),
                WorkspaceTabRef::Terminal(term_1.id.clone()),
                WorkspaceTabRef::Chat(chat_3.chat_id.clone()),
            ]
        );

        // Pin chat_2, then verify new chat and promoted terminal drawer both append to the tail.
        assert!(store.set_chat_pinned(&chat_2.chat_id, true, cx).unwrap());
        let chat_4 = store
            .create_chat(Some(ws.id.clone()), None, Some("Chat 4".to_string()), cx)
            .expect("chat_4");
        let drawer = store
            .open_or_create_chat_drawer(&chat_1.chat_id, cx)
            .expect("open drawer");

        assert!(
            store
                .promote_terminal_drawer_to_tab(&drawer.id, cx)
                .expect("promote drawer")
        );

        assert_eq!(
            store.workspace_tabs(&ws.id),
            vec![
                WorkspaceTabRef::Chat(chat_2.chat_id.clone()),
                WorkspaceTabRef::Chat(chat_1.chat_id.clone()),
                WorkspaceTabRef::Terminal(term_1.id.clone()),
                WorkspaceTabRef::Chat(chat_3.chat_id.clone()),
                WorkspaceTabRef::Chat(chat_4.chat_id.clone()),
                WorkspaceTabRef::Terminal(drawer.id.clone()),
            ]
        );

        // Simulate missing persisted `tab_order` for this workspace (legacy/fresh hydration):
        // creating a new chat must still append after all existing chats AND terminals.
        store.layout.tab_order.remove(&ws.id);
        let before_missing_order = store.workspace_tabs(&ws.id);
        let chat_5 = store
            .create_chat(Some(ws.id.clone()), None, Some("Chat 5".to_string()), cx)
            .expect("chat_5");

        let mut expected_after_chat_5 = before_missing_order;
        expected_after_chat_5.push(WorkspaceTabRef::Chat(chat_5.chat_id.clone()));
        assert_eq!(store.workspace_tabs(&ws.id), expected_after_chat_5);

        // Importing open external chats also appends them to the tail in order.
        let default_pid = store.default_provider().map(|p| p.id.as_str().to_string());

        let mut imp_1 = ChatRecord::test(
            "imported-1",
            ws.id.clone(),
            default_pid.as_deref(),
            ws.root_path.clone(),
        );
        imp_1.title = "Imported 1".to_string();

        let mut imp_2 = ChatRecord::test(
            "imported-2",
            ws.id.clone(),
            default_pid.as_deref(),
            ws.root_path.clone(),
        );
        imp_2.title = "Imported 2".to_string();
        store.integrate_imported_chats(vec![imp_1.clone(), imp_2.clone()], None, cx);

        let mut expected_tabs = expected_after_chat_5;
        expected_tabs.push(WorkspaceTabRef::Chat(imp_1.chat_id.clone()));
        expected_tabs.push(WorkspaceTabRef::Chat(imp_2.chat_id.clone()));
        assert_eq!(store.workspace_tabs(&ws.id), expected_tabs);

        for chat_id in [
            &chat_1.chat_id,
            &chat_2.chat_id,
            &chat_3.chat_id,
            &chat_4.chat_id,
            &chat_5.chat_id,
        ] {
            store.ensure_chat_persisted(chat_id);
        }

        store.runtime.persist_local_chat(imp_1);
        store.runtime.persist_local_chat(imp_2);

        (ws.id, expected_tabs)
    });

    cx.run_until_parked();

    let hydrated = runtime
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate shell state");
    let rehydrated_store = cx.update(|cx| {
        cx.new(|cx| AppState::hydrate(runtime.clone(), hydrated, WindowAppearance::Light, cx))
    });
    rehydrated_store.read_with(cx, |store, _| {
        assert_eq!(store.workspace_tabs(&ws_id), expected_tabs);
    });
}
