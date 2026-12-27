use std::fs;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use gpui::{
    Bounds, DisplayId, EntityInputHandler, Focusable, Modifiers, MouseButton, MouseDownEvent,
    MouseUpEvent, OperatingSystem, TestAppContext, VisualTestContext, WindowBounds,
    WindowVisibility, point, px, size,
};
use gpui_tokio::Tokio;
use nmd_app_core::HIDDEN_PUBLISHER_COALESCE_MS;
use nmd_base::id::{ChatId, ProviderId, TranscriptItemId};
use nmd_chat::agent_client::{
    ClientEvent, PromptOutcome, PromptStopReason, TranscriptEvent, TurnUsageMetricsSample,
    TurnUsageMetricsScope,
};
use nmd_chat::metrics_tracker::parse_cached_turn_metrics;
use nmd_chat::test_support::{ScriptedAgentClient, ScriptedAgentFactoryExt, TurnScript};
use nmd_chat_ui::PreparedRow;
use nmd_i18n::{ActiveLocale, ResolvedLocale};
use nmd_protocol::chat::{
    AssistantMessageItem, ChatPatch, ChatPhase, ChatSnapshot, TranscriptItem, TurnOutcome,
    TurnStatusItem, UserMessageItem, ViewCursor, ViewOp, ViewSlotPatch, ViewSlots,
};
use nmd_protocol::state::FrameRateLimit;
use nmd_storage::preferences::{
    AppPreferencesPatch, LocalePreference, StatusBarItemId, ThemePreference,
};
use nmd_ui::{ActiveTheme, OverlayMotion, is_select_open};
use parking_lot::Mutex;
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::time::sleep;

use super::super::test_support::{AppTestHarness, wait_until};
use crate::app_runtime::AppRuntime;
use crate::app_state::{ActiveSurface, detect_os_system_locale, parse_locale_tag};
use crate::window::{
    DEFAULT_WINDOW_HEIGHT, DEFAULT_WINDOW_WIDTH, MACOS_TRAFFIC_LIGHT_X, MACOS_TRAFFIC_LIGHT_Y,
    MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH, PersistedWindowBounds,
    main_window_options_with_saved_bounds, resolve_window_bounds,
};
#[cfg(target_os = "windows")]
use crate::window::{TITLEBAR_HEIGHT, WINDOWS_CAPTION_BUTTON_WIDTH};

#[gpui::test]
async fn main_view_mounts_switches_surfaces_and_persists_theme_and_locale(cx: &mut TestAppContext) {
    let h = AppTestHarness::disk(cx);

    let tokio_probe = h
        .visual_cx
        .update(|_window, cx| Tokio::spawn(cx, async { true }));
    assert!(tokio_probe.await.expect("tokio bridge ready"));
    let initial_surface = h
        .view
        .read_with(h.visual_cx, |main_view, cx| main_view.active_surface(cx));
    assert_eq!(initial_surface, ActiveSurface::Workspace);

    h.view.update(h.visual_cx, |main_view, cx| {
        main_view.set_surface(ActiveSurface::Feed, cx);
        main_view.toggle_quick_appearance(cx);
        main_view.toggle_locale(cx);
    });

    h.visual_cx.run_until_parked();
    let updated_surface = h
        .view
        .read_with(h.visual_cx, |main_view, cx| main_view.active_surface(cx));
    assert_eq!(updated_surface, ActiveSurface::Feed);
    let (is_dark, locale) = h
        .visual_cx
        .update(|_window, cx| (cx.theme().is_dark(), cx.ui_locale()));
    assert!(is_dark);
    assert_eq!(locale, ResolvedLocale::ZhCn);

    // Reopen SQLite from disk and verify preferences survived restart.
    h.runtime.flush_db().await;

    let reopened = AppRuntime::open_at(h.temp_dir.path().to_path_buf()).expect("reopen bridge");
    let hydrated = reopened.hydrate_initial_state().expect("rehydrate");
    assert_eq!(
        hydrated.persisted_app_state.preferences.locale,
        LocalePreference::ZhCn
    );
    assert_eq!(
        hydrated.persisted_app_state.preferences.theme,
        ThemePreference::Dark
    );
}

#[gpui::test]
async fn background_chat_phase_update_isolates_topbar_and_active_workspace_view(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);
    let store = h.store();

    let (bg_chat, active_chat) = store.update(h.visual_cx, |store, cx| {
        let ws = store
            .add_workspace("/tmp/iso-repo".to_string(), Some("Iso".to_string()), cx)
            .expect("add workspace");

        let c_bg = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Background".to_string()),
                cx,
            )
            .expect("create bg chat");

        let c_active = store
            .create_chat(Some(ws.id), None, Some("Active".to_string()), cx)
            .expect("create active chat");

        (c_bg, c_active)
    });

    h.visual_cx.run_until_parked();
    assert_eq!(
        store.read_with(h.visual_cx, |store, _| store.active_chat_id().cloned()),
        Some(active_chat.chat_id)
    );

    let (topbar_before, chat_before, composer_before, status_before, sidebar_before) =
        h.view.read_with(h.visual_cx, |v, cx| {
            let ws_view = v.workspace_view().read(cx);
            let chat_view = ws_view
                .active_chat_pane()
                .expect("active chat pane mounted");

            (
                v.topbar_render_count(cx),
                chat_view.read(cx).render_count(),
                ws_view.composer_view().read(cx).render_count(),
                ws_view.status_bar().read(cx).render_count(),
                v.sidebar_render_count(cx),
            )
        });

    // Mutate only the background chat's status multiple times.
    store.update(h.visual_cx, |store, cx| {
        store.update_chat_phase(&bg_chat.chat_id, ChatPhase::Prompting, cx);
    });
    h.visual_cx.run_until_parked();
    store.update(h.visual_cx, |store, cx| {
        store.update_chat_phase(&bg_chat.chat_id, ChatPhase::AwaitingPermission, cx);
    });
    h.visual_cx.run_until_parked();

    let (topbar_after, chat_after, composer_after, status_after, sidebar_after) =
        h.view.read_with(h.visual_cx, |v, cx| {
            let ws_view = v.workspace_view().read(cx);
            let chat_view = ws_view
                .active_chat_pane()
                .expect("active chat pane mounted");

            (
                v.topbar_render_count(cx),
                chat_view.read(cx).render_count(),
                ws_view.composer_view().read(cx).render_count(),
                ws_view.status_bar().read(cx).render_count(),
                v.sidebar_render_count(cx),
            )
        });

    assert_eq!(
        topbar_after, topbar_before,
        "TopbarView must not rerender on background chat phase changes"
    );
    assert_eq!(
        chat_after, chat_before,
        "Active ChatView must not rerender on background chat phase changes"
    );
    assert_eq!(
        composer_after, composer_before,
        "ComposerView must not rerender on background chat phase changes"
    );
    assert_eq!(
        status_after, status_before,
        "StatusBar must not rerender on background chat phase changes"
    );
    assert!(
        sidebar_after > sidebar_before,
        "SidebarView should update its status dot for background chat phase changes"
    );
}

#[gpui::test]
async fn desktop_notifications_fire_for_background_approval_and_unfocused_turn_complete(
    cx: &mut TestAppContext,
) {
    use nmd_chat::host_events::{HostAttentionEvent, HostAttentionType, HostEvent};
    use nmd_protocol::chat::TurnOutcome;

    use crate::notifications::{DesktopNotification, DesktopNotificationType};

    let mut h = AppTestHarness::builder().raw().mount(cx);
    let store = h.store();

    let captured = Arc::new(Mutex::new(Vec::<DesktopNotification>::new()));
    let sink = Arc::clone(&captured);

    let (ws_id, bg_chat, active_chat) = store.update(h.visual_cx, |store, cx| {
        store.set_notification_sink_for_test(Some(Rc::new(move |note| {
            sink.lock().push(note);
        })));
        store.set_window_visible(true, cx);
        store.set_window_active(true, cx);

        store.patch_preferences(
            AppPreferencesPatch {
                notify_on_approval: Some(true),
                notify_on_turn_complete: Some(true),
                ..AppPreferencesPatch::default()
            },
            cx,
        );

        let ws = store
            .add_workspace(
                "/tmp/notify-ws".to_string(),
                Some("NotifyWS".to_string()),
                cx,
            )
            .expect("add workspace");

        let bg = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Background Job".to_string()),
                cx,
            )
            .expect("create bg chat");

        let active = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Foreground Chat".to_string()),
                cx,
            )
            .expect("create active chat");

        (ws.id, bg, active)
    });

    h.visual_cx.run_until_parked();

    let make_attention = |chat_id: &ChatId, chat_title: &str, ty: HostAttentionType| {
        HostEvent::Attention(Box::new(HostAttentionEvent {
            chat_id: chat_id.clone(),
            workspace_id: ws_id.clone(),
            chat_title: chat_title.to_string(),
            ty,
            title: chat_title.to_string(),
            body: String::new(),
            at_ms: 1,
        }))
    };

    let make_settled = |chat_id: &ChatId, outcome: TurnOutcome| HostEvent::TurnSettled {
        chat_id: chat_id.clone(),
        workspace_id: ws_id.clone(),
        outcome,
        assistant_text: String::new(),
        correlation_id: None,
    };

    // Foreground active chat in active window must stay silent.
    store.update(h.visual_cx, |store, cx| {
        store.handle_host_event(
            make_attention(
                &active_chat.chat_id,
                "Foreground Chat",
                HostAttentionType::TurnFinished,
            ),
            cx,
        );

        store.handle_host_event(
            make_settled(&active_chat.chat_id, TurnOutcome::Completed),
            cx,
        );
    });

    assert!(captured.lock().is_empty());

    // Background chat waiting for approval must emit ApprovalNeeded.
    store.update(h.visual_cx, |store, cx| {
        store.handle_host_event(
            make_attention(
                &bg_chat.chat_id,
                "Background Job",
                HostAttentionType::ApprovalNeeded,
            ),
            cx,
        );
    });

    {
        let notes = captured.lock();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].ty, DesktopNotificationType::ApprovalNeeded);
        assert!(notes[0].body.contains("Background Job"));
    }

    // Active chat finishing while the window is unfocused must emit TurnComplete once per turn
    // (deduplicating paired Attention + TurnSettled) and mark unread.
    store.update(h.visual_cx, |store, cx| {
        store.set_window_active(false, cx);

        store.handle_host_event(
            make_attention(
                &active_chat.chat_id,
                "Foreground Chat",
                HostAttentionType::TurnFinished,
            ),
            cx,
        );

        store.handle_host_event(
            make_settled(&active_chat.chat_id, TurnOutcome::Completed),
            cx,
        );

        store.handle_host_event(
            make_attention(
                &bg_chat.chat_id,
                "Background Job",
                HostAttentionType::TurnFinished,
            ),
            cx,
        );

        store.handle_host_event(make_settled(&bg_chat.chat_id, TurnOutcome::Completed), cx);
    });

    {
        let notes = captured.lock();
        assert_eq!(notes.len(), 3);
        assert_eq!(notes[1].ty, DesktopNotificationType::TurnComplete);
        assert!(notes[1].body.contains("Foreground Chat"));
        assert_eq!(notes[2].ty, DesktopNotificationType::TurnComplete);
        assert!(notes[2].body.contains("Background Job"));
    }

    let unread_of = |chat_id: &ChatId, cx: &VisualTestContext| {
        store
            .read_with(cx, |store, _| {
                store
                    .chats()
                    .iter()
                    .find(|chat| &chat.chat_id == chat_id)
                    .map(|chat| chat.activity.has_unread)
            })
            .expect("chat exists")
    };
    assert!(unread_of(&active_chat.chat_id, h.visual_cx));
    assert!(unread_of(&bg_chat.chat_id, h.visual_cx));

    // Regaining window focus must immediately clear unread on the active foreground tab and
    // notify subscribers, while leaving background tabs unread until selected.
    let notify_count = Arc::new(AtomicUsize::new(0));
    let notify_counter = Arc::clone(&notify_count);

    let _sub = h.visual_cx.update(|_, cx| {
        cx.observe(&store, move |_, _| {
            notify_counter.fetch_add(1, Ordering::SeqCst);
        })
    });

    store.update(h.visual_cx, |store, cx| {
        store.set_window_active(true, cx);
    });
    h.visual_cx.run_until_parked();
    assert!(!unread_of(&active_chat.chat_id, h.visual_cx));
    assert!(unread_of(&bg_chat.chat_id, h.visual_cx));
    assert!(notify_count.load(Ordering::SeqCst) >= 1);

    // If the window regains focus while on Feed, the workspace tab stays unread until returning to
    // the Workspace surface.
    store.update(h.visual_cx, |store, cx| {
        store.set_surface(ActiveSurface::Feed, cx);
        store.set_window_active(false, cx);
        store.handle_host_event(
            make_settled(&active_chat.chat_id, TurnOutcome::Completed),
            cx,
        );
        store.set_window_active(true, cx);
    });

    assert!(unread_of(&active_chat.chat_id, h.visual_cx));
    store.update(h.visual_cx, |store, cx| {
        store.set_surface(ActiveSurface::Workspace, cx);
    });
    assert!(!unread_of(&active_chat.chat_id, h.visual_cx));

    // Restoring from minimized must clear unread even if activation precedes visibility.
    store.update(h.visual_cx, |store, cx| {
        store.set_window_visible(false, cx);
        store.set_window_active(false, cx);
        store.handle_host_event(
            make_settled(&active_chat.chat_id, TurnOutcome::Completed),
            cx,
        );
        store.set_window_active(true, cx);
    });

    assert!(unread_of(&active_chat.chat_id, h.visual_cx));
    store.update(h.visual_cx, |store, cx| {
        store.set_window_visible(true, cx);
    });
    assert!(!unread_of(&active_chat.chat_id, h.visual_cx));
}

#[gpui::test]
async fn desktop_notifications_toggle_harness_output_preview_detail(cx: &mut TestAppContext) {
    use nmd_chat::host_events::{HostAttentionEvent, HostAttentionType, HostEvent};

    use crate::app_state::ChatActivitySummary;
    use crate::notifications::{DesktopNotification, DesktopNotificationType};

    let mut h = AppTestHarness::builder().raw().mount(cx);
    let store = h.store();

    let captured = Arc::new(Mutex::new(Vec::<DesktopNotification>::new()));
    let sink = Arc::clone(&captured);

    let (ws_id, bg_chat) = store.update(h.visual_cx, |store, cx| {
        assert!(
            store.preferences().notify_show_output_preview,
            "notify_show_output_preview must default to true"
        );
        store.set_notification_sink_for_test(Some(Rc::new(move |note| {
            sink.lock().push(note);
        })));
        store.set_window_visible(true, cx);
        store.set_window_active(true, cx);

        store.patch_preferences(
            AppPreferencesPatch {
                notify_on_approval: Some(true),
                notify_on_turn_complete: Some(true),
                ..AppPreferencesPatch::default()
            },
            cx,
        );

        let ws = store
            .add_workspace(
                "/tmp/notify-preview-ws".to_string(),
                Some("PreviewWS".to_string()),
                cx,
            )
            .expect("add workspace");

        let bg = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Refactor Task".to_string()),
                cx,
            )
            .expect("create bg chat");

        let _active = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Foreground".to_string()),
                cx,
            )
            .expect("create active chat");

        (ws.id, bg)
    });

    let emit_attention = |ty: HostAttentionType, body: &str| {
        HostEvent::Attention(Box::new(HostAttentionEvent {
            chat_id: bg_chat.chat_id.clone(),
            workspace_id: ws_id.clone(),
            chat_title: "Refactor Task".to_string(),
            ty,
            title: "Refactor Task".to_string(),
            body: body.to_string(),
            at_ms: 1,
        }))
    };

    // With notify_show_output_preview enabled (default), notifications show Harness output details.
    store.update(h.visual_cx, |store, cx| {
        store.sync_chat_activity(
            &bg_chat.chat_id,
            ChatActivitySummary {
                latest_preview: Some("OK, all checks passed.".to_string()),
                pending_blocker_title: Some("Run cargo test".to_string()),
                ..ChatActivitySummary::default()
            },
            cx,
        );

        store.handle_host_event(
            emit_attention(HostAttentionType::ApprovalNeeded, "Run cargo test"),
            cx,
        );
        store.handle_host_event(
            emit_attention(HostAttentionType::TurnFinished, "OK, all checks passed."),
            cx,
        );
    });

    {
        let notes = captured.lock();
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].ty, DesktopNotificationType::ApprovalNeeded);
        assert!(notes[0].title.contains("Refactor Task"));
        assert_eq!(notes[0].body, "Run cargo test");
        assert_eq!(notes[1].ty, DesktopNotificationType::TurnComplete);
        assert!(notes[1].title.contains("Refactor Task"));
        assert_eq!(notes[1].body, "OK, all checks passed.");
    }

    captured.lock().clear();

    // Disabling notify_show_output_preview hides Harness output and uses generic localized text.
    store.update(h.visual_cx, |store, cx| {
        store.patch_preferences(
            AppPreferencesPatch {
                notify_show_output_preview: Some(false),
                ..AppPreferencesPatch::default()
            },
            cx,
        );

        store.handle_host_event(
            emit_attention(HostAttentionType::ApprovalNeeded, "Run cargo test"),
            cx,
        );
        store.handle_host_event(
            emit_attention(HostAttentionType::TurnFinished, "OK, all checks passed."),
            cx,
        );
    });

    {
        let notes = captured.lock();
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
fn main_window_options_use_expected_geometry(cx: &mut TestAppContext) {
    let options = cx.read(|cx| main_window_options_with_saved_bounds(None, cx));
    let min_size = options.window_min_size.expect("min size configured");
    let titlebar = options.titlebar.expect("titlebar configured");
    let bounds = options
        .window_bounds
        .expect("window bounds configured")
        .get_bounds();

    assert_eq!(f32::from(bounds.size.width), DEFAULT_WINDOW_WIDTH);
    assert_eq!(f32::from(bounds.size.height), DEFAULT_WINDOW_HEIGHT);
    assert_eq!(f32::from(min_size.width), MIN_WINDOW_WIDTH);
    assert_eq!(f32::from(min_size.height), MIN_WINDOW_HEIGHT);
    assert_eq!(
        titlebar.appears_transparent,
        cfg!(any(target_os = "macos", target_os = "windows"))
    );

    if cfg!(target_os = "macos") {
        let traffic_light = titlebar
            .traffic_light_position
            .expect("traffic light position configured on macOS");
        assert_eq!(f32::from(traffic_light.x), MACOS_TRAFFIC_LIGHT_X);
        assert_eq!(f32::from(traffic_light.y), MACOS_TRAFFIC_LIGHT_Y);
    } else {
        assert!(titlebar.traffic_light_position.is_none());
    }
}

#[gpui::test]
async fn window_visibility_throttles_streaming_and_flushes_on_restore(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::new(cx);
    let workspace_dir = h.temp_dir.path().join("visibility-repo");
    fs::create_dir_all(&workspace_dir).expect("create workspace dir");
    let store = h.store();

    let chat = store.update(h.visual_cx, |store, cx| {
        store
            .add_workspace(workspace_dir.display().to_string(), None, cx)
            .expect("add workspace");
        store
            .create_chat(None, None, Some("Visibility throttle".to_string()), cx)
            .expect("create chat")
    });

    h.visual_cx.run_until_parked();
    let chat_view = h.active_chat_view();

    chat_view.update(h.visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat.chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("u-1"),
                        turn: 1,
                        text: "Stream slowly".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        async_question_replies: None,
                        created_at_ms: 1_700_000_000_000,
                    })),
                    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                        id: TranscriptItemId::from("a-1"),
                        turn: 1,
                        text: "Initial".to_string(),
                        images: None,
                        async_questions: None,
                        streaming: true,
                        created_at_ms: 1_700_000_000_100,
                    })),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Prompting,
                    title: "Visibility throttle".to_string(),
                    active_turn_started_at_ms: Some(1_700_000_000_000),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    h.visual_cx.run_until_parked();
    assert!(store.read_with(h.visual_cx, |s, _| s.is_window_visible()));
    assert_eq!(h.runtime.chat_runtime_ref().stream_coalesce_ms(), 16);
    assert!(chat_view.read_with(h.visual_cx, |pane, _| pane.is_window_visible()));
    assert!(chat_view.read_with(h.visual_cx, |pane, _| pane.is_elapsed_ticker_active()));

    // Hide the window (minimized, Cmd+H, or occluded).
    h.visual_cx
        .simulate_visibility_change(WindowVisibility::Hidden);
    h.visual_cx.run_until_parked();

    assert!(!store.read_with(h.visual_cx, |s, _| s.is_window_visible()));
    assert_eq!(
        h.runtime.chat_runtime_ref().stream_coalesce_ms(),
        HIDDEN_PUBLISHER_COALESCE_MS
    );
    assert!(!chat_view.read_with(h.visual_cx, |pane, _| pane.is_window_visible()));
    assert!(!chat_view.read_with(h.visual_cx, |pane, _| pane.is_elapsed_ticker_active()));
    let (reconciles_before, renders_before) = chat_view.read_with(h.visual_cx, |pane, _| {
        (pane.reconcile_count(), pane.render_count())
    });

    for rev in 2..=6 {
        chat_view.update(h.visual_cx, |pane, cx| {
            pane.apply_patches_batch(
                &[ChatPatch {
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

        h.visual_cx.run_until_parked();
    }

    let (reconciles_hidden, renders_hidden, has_deferred, hidden_item_text) =
        chat_view.read_with(h.visual_cx, |pane, _| {
            let text = pane.items().iter().find_map(|item| match item {
                TranscriptItem::AssistantMessage(msg) => Some(msg.text.clone()),
                _ => None,
            });

            (
                pane.reconcile_count(),
                pane.render_count(),
                pane.has_deferred_updates(),
                text,
            )
        });

    assert_eq!(
        reconciles_hidden, reconciles_before,
        "hidden streaming patches must skip transcript row reconciliation"
    );
    assert_eq!(
        renders_hidden, renders_before,
        "hidden streaming patches must not trigger ChatView redraws"
    );
    assert!(has_deferred);
    assert_eq!(
        hidden_item_text.as_deref(),
        Some("Initial chunk-2 chunk-3 chunk-4 chunk-5 chunk-6")
    );

    // Restore visibility and confirm a single flush reconciles all buffered text.
    h.visual_cx
        .simulate_visibility_change(WindowVisibility::Visible);
    h.visual_cx.run_until_parked();
    assert!(store.read_with(h.visual_cx, |s, _| s.is_window_visible()));
    assert_eq!(h.runtime.chat_runtime_ref().stream_coalesce_ms(), 16);
    assert!(chat_view.read_with(h.visual_cx, |pane, _| pane.is_window_visible()));
    assert!(chat_view.read_with(h.visual_cx, |pane, _| pane.is_elapsed_ticker_active()));

    let (reconciles_after, has_deferred_after, rendered_text) =
        chat_view.read_with(h.visual_cx, |pane, _| {
            let text = pane.rows().iter().find_map(|row| match row.as_ref() {
                PreparedRow::AssistantMarkdown(assistant) => {
                    assistant.preview_text.as_ref().map(ToString::to_string)
                }
                _ => None,
            });

            (pane.reconcile_count(), pane.has_deferred_updates(), text)
        });

    assert_eq!(
        reconciles_after,
        reconciles_before + 1,
        "restoring visibility must flush buffered streaming patches in one reconcile"
    );
    assert!(!has_deferred_after);
    assert_eq!(
        rendered_text.as_deref(),
        Some("Initial chunk-2 chunk-3 chunk-4 chunk-5 chunk-6")
    );
}

#[gpui::test]
async fn frame_rate_limit_setting_and_display_refresh_update_coalescing(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::new(cx);
    let workspace_dir = h.temp_dir.path().join("fps-repo");
    fs::create_dir_all(&workspace_dir).expect("create workspace dir");
    let store = h.store();
    let overlays = h.overlays();
    let settings_dialog = h.view.update(h.visual_cx, |v, cx| v.settings_dialog(cx));

    let chat = store.update(h.visual_cx, |store, cx| {
        store
            .add_workspace(workspace_dir.display().to_string(), None, cx)
            .expect("add workspace");
        store
            .create_chat(None, None, Some("Frame pacing".to_string()), cx)
            .expect("create chat")
    });

    h.visual_cx.run_until_parked();

    // Default VSync tracks the initial 60Hz TestDisplay refresh interval (16ms).
    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.frame_rate_limit()),
        FrameRateLimit::Vsync
    );
    assert_eq!(h.runtime.chat_runtime_ref().stream_coalesce_ms(), 16);

    // Moving to a 144Hz display under VSync lowers backend coalescing to 6ms.
    h.visual_cx.simulate_display_refresh_interval_change(
        DisplayId::new(1),
        Some(Duration::from_secs(1) / 144),
    );
    h.visual_cx.run_until_parked();
    assert_eq!(h.runtime.chat_runtime_ref().stream_coalesce_ms(), 6);

    // Open Settings -> General and verify the frame rate dropdown renders and toggles.
    overlays.update(h.visual_cx, |o, cx| {
        o.open_settings(cx);
    });
    h.visual_cx.run_until_parked();
    settings_dialog.update(h.visual_cx, |dialog, cx| {
        dialog.scroll_to_bottom_for_test(cx);
    });
    h.visual_cx.run_until_parked();
    h.click("settings-frame-rate-select");

    assert!(
        h.visual_cx
            .read(|cx| is_select_open("settings-frame-rate-select", cx))
    );

    // Escape closes the dropdown without dismissing the Settings modal.
    h.visual_cx.simulate_keystrokes("escape");
    h.visual_cx.run_until_parked();
    assert!(
        !h.visual_cx
            .read(|cx| is_select_open("settings-frame-rate-select", cx))
    );
    assert!(overlays.read_with(h.visual_cx, |o, _| o.is_settings_open()));

    // Verify all explicit FPS options update backend coalescing and persist cleanly.
    let cases = [
        (FrameRateLimit::Fps144, 6),
        (FrameRateLimit::Fps120, 8),
        (FrameRateLimit::Fps60, 16),
        (FrameRateLimit::Fps30, 33),
        (FrameRateLimit::Vsync, 6),
    ];

    for (limit, expected_ms) in cases {
        store.update(h.visual_cx, |store, cx| {
            store.patch_preferences(
                AppPreferencesPatch {
                    frame_rate_limit: Some(limit),
                    ..AppPreferencesPatch::default()
                },
                cx,
            );
        });

        h.visual_cx.run_until_parked();
        assert_eq!(
            h.runtime.chat_runtime_ref().stream_coalesce_ms(),
            expected_ms
        );

        let hydrated = h
            .runtime
            .rehydrate_state_for_test()
            .await
            .expect("rehydrate saved preferences");

        assert_eq!(
            hydrated.persisted_app_state.preferences.frame_rate_limit,
            limit
        );
    }

    // Verify 30 fps pacing coalesces back-to-back streaming patches until the 33ms interval elapses.
    store.update(h.visual_cx, |store, cx| {
        store.patch_preferences(
            AppPreferencesPatch {
                frame_rate_limit: Some(FrameRateLimit::Fps30),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    });

    overlays.update(h.visual_cx, |o, cx| {
        o.dismiss_dialogs(cx);
    });
    h.visual_cx.run_until_parked();

    let chat_view = h.active_chat_view();

    chat_view.update(h.visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat.chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 1,
                    total_items: 1,
                },
                items: vec![TranscriptItem::AssistantMessage(Box::new(
                    AssistantMessageItem {
                        id: TranscriptItemId::from("a-fps"),
                        turn: 1,
                        text: "Start".to_string(),
                        images: None,
                        async_questions: None,
                        streaming: true,
                        created_at_ms: 1_700_000_000_000,
                    },
                ))],
                slots: ViewSlots {
                    phase: ChatPhase::Prompting,
                    title: "Frame pacing".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    h.visual_cx.run_until_parked();
    let reconciles_before = chat_view.read_with(h.visual_cx, |pane, _| pane.reconcile_count());

    for rev in 2..=4 {
        chat_view.update(h.visual_cx, |pane, cx| {
            pane.apply_patches_batch(
                &[ChatPatch {
                    chat_id: chat.chat_id.clone(),
                    from_revision: rev - 1,
                    to_revision: rev,
                    ops: vec![ViewOp::AppendText {
                        item_id: TranscriptItemId::from("a-fps"),
                        delta: format!(" p{rev}"),
                    }],
                }],
                cx,
            );
        });
    }

    h.visual_cx.run_until_parked();

    assert_eq!(
        chat_view.read_with(h.visual_cx, |pane, _| pane.reconcile_count()),
        reconciles_before + 1,
        "first patch flushes immediately while rapid follow-up patches wait for the 30fps budget"
    );
    assert!(chat_view.read_with(h.visual_cx, |pane, _| pane.has_deferred_updates()));

    h.visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(35));
    h.visual_cx.run_until_parked();
    assert_eq!(
        chat_view.read_with(h.visual_cx, |pane, _| pane.reconcile_count()),
        reconciles_before + 2
    );
    assert!(!chat_view.read_with(h.visual_cx, |pane, _| pane.has_deferred_updates()));

    let final_text = chat_view.read_with(h.visual_cx, |pane, _| {
        pane.rows().iter().find_map(|row| match row.as_ref() {
            PreparedRow::AssistantMarkdown(assistant) => {
                assistant.preview_text.as_ref().map(ToString::to_string)
            }
            _ => None,
        })
    });
    assert_eq!(final_text.as_deref(), Some("Start p2 p3 p4"));
}

#[cfg(target_os = "windows")]
#[gpui::test]
async fn windows_topbar_renders_flush_right_window_control_buttons(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::new(cx);

    let viewport = h.visual_cx.update(|window, _cx| window.viewport_size());
    let strip = h
        .bounds("topbar-window-controls")
        .expect("Windows caption strip bounds");
    let min_bounds = h
        .bounds("window-control-minimize")
        .expect("Windows minimize button bounds");

    let max_bounds = h
        .bounds("window-control-maximize")
        .expect("Windows maximize button bounds");
    let close_bounds = h
        .bounds("window-control-close")
        .expect("Windows close button bounds");

    assert_eq!(min_bounds.size.width, px(WINDOWS_CAPTION_BUTTON_WIDTH));
    assert_eq!(max_bounds.size.width, px(WINDOWS_CAPTION_BUTTON_WIDTH));
    assert_eq!(close_bounds.size.width, px(WINDOWS_CAPTION_BUTTON_WIDTH));
    assert_eq!(strip.size.height, px(TITLEBAR_HEIGHT));
    assert_eq!(min_bounds.size.height, px(TITLEBAR_HEIGHT));
    assert_eq!(close_bounds.size.height, px(TITLEBAR_HEIGHT));
    assert!(min_bounds.origin.x < max_bounds.origin.x);
    assert!(max_bounds.origin.x < close_bounds.origin.x);
    assert!(
        (close_bounds.right() - viewport.width).abs() <= px(1.0),
        "close button should sit flush against the window right edge"
    );
    assert_eq!(close_bounds.origin.y, px(0.0));
}

#[gpui::test]
async fn topbar_breadcrumb_inline_rename_selects_old_title_and_cancels_on_outside_click(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);
    let store = h.store();
    let topbar = h.view.read_with(h.visual_cx, |v, _| v.topbar().clone());

    let chat = store.update(h.visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/niumadev-repo".to_string(),
                Some("NiuMaDev".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(
                Some(ws.id),
                None,
                Some("Windows UI Display Issues".to_string()),
                cx,
            )
            .expect("create named chat")
    });

    h.visual_cx.run_until_parked();
    let title_bounds = h
        .bounds("breadcrumb-chat-title")
        .expect("breadcrumb chat title bounds");
    let title_text_bounds = h
        .bounds("breadcrumb-chat-title-text")
        .expect("breadcrumb chat title text bounds");

    h.visual_cx.simulate_event(MouseDownEvent {
        position: title_bounds.center(),
        modifiers: Modifiers::none(),
        button: MouseButton::Left,
        click_count: 2,
        first_mouse: false,
    });

    h.visual_cx.simulate_event(MouseUpEvent {
        position: title_bounds.center(),
        modifiers: Modifiers::none(),
        button: MouseButton::Left,
        click_count: 2,
    });

    h.visual_cx.run_until_parked();
    let rename_input = topbar.read_with(h.visual_cx, |bar, _| {
        assert!(bar.is_renaming(), "double-click should enter inline rename");
        bar.rename_input().clone()
    });

    assert!(h.bounds("breadcrumb-chat-title").is_none());
    let rename_bounds = h
        .bounds("breadcrumb-chat-rename")
        .expect("inline rename container bounds");
    let rename_text_bounds = h
        .bounds("text-input-inline-slot")
        .expect("inline rename text slot bounds");

    assert_eq!(rename_bounds.size.height, px(26.0));
    assert_eq!(title_bounds.size.height, px(26.0));
    assert_eq!(
        rename_bounds.origin, title_bounds.origin,
        "inline rename chip origin must match display chip origin"
    );
    assert_eq!(
        rename_text_bounds.origin, title_text_bounds.origin,
        "entering inline rename must not shift title text horizontally or vertically"
    );
    assert_eq!(
        rename_text_bounds.size.height, title_text_bounds.size.height,
        "inline rename line height must match display title line height"
    );
    assert!(
        rename_bounds.size.width < px(260.0),
        "inline rename should hug the title instead of expanding to a wide pill, got {:?}",
        rename_bounds.size.width
    );

    rename_input.update_in(h.visual_cx, |input, window, cx| {
        assert_eq!(input.text(), "Windows UI Display Issues");
        assert_eq!(input.selected_text(), Some("Windows UI Display Issues"));
        assert!(input.focus_handle(cx).is_focused(window));
        input.replace_text_in_range(None, "Unsaved Draft Title", window, cx);
        assert_eq!(input.text(), "Unsaved Draft Title");
    });

    h.visual_cx.run_until_parked();

    // Clicking inside the rename input keeps editing active.
    let updated_rename_bounds = h
        .bounds("breadcrumb-chat-rename")
        .expect("rename bounds after typing");
    h.visual_cx
        .simulate_click(updated_rename_bounds.center(), Modifiers::none());
    h.visual_cx.run_until_parked();
    assert!(
        topbar.read_with(h.visual_cx, |bar, _| bar.is_renaming()),
        "clicking inside the inline rename input must keep rename mode active"
    );

    // Clicking outside the rename input cancels editing and preserves the previous title.
    let outside_point = point(
        updated_rename_bounds.center().x,
        updated_rename_bounds.bottom() + px(120.0),
    );
    h.visual_cx.simulate_click(outside_point, Modifiers::none());
    h.visual_cx.run_until_parked();

    assert!(
        !topbar.read_with(h.visual_cx, |bar, _| bar.is_renaming()),
        "clicking outside the inline rename input must cancel rename mode"
    );
    assert!(h.bounds("breadcrumb-chat-rename").is_none());
    assert!(h.bounds("breadcrumb-chat-title").is_some());
    assert_eq!(
        store.read_with(h.visual_cx, |s, _| {
            s.active_chat().map(|entry| entry.title.clone())
        }),
        Some("Windows UI Display Issues".to_string())
    );

    // Entering rename via the overflow menu also pre-fills and selects the existing title,
    // and pressing Enter commits the updated title.
    h.click("topbar-more-menu-trigger");
    h.click("topbar-rename-chat");
    assert!(topbar.read_with(h.visual_cx, |bar, _| bar.is_renaming()));

    rename_input.update_in(h.visual_cx, |input, window, cx| {
        assert_eq!(input.text(), "Windows UI Display Issues");
        assert_eq!(input.selected_text(), Some("Windows UI Display Issues"));
        input.replace_text_in_range(None, "Committed Breadcrumb Title", window, cx);
    });

    h.visual_cx.simulate_keystrokes("enter");
    h.visual_cx.run_until_parked();
    assert!(!topbar.read_with(h.visual_cx, |bar, _| bar.is_renaming()));
    assert_eq!(
        store.read_with(h.visual_cx, |s, _| {
            s.chats()
                .iter()
                .find(|entry| entry.chat_id == chat.chat_id)
                .map(|entry| entry.title.clone())
        }),
        Some("Committed Breadcrumb Title".to_string())
    );

    // Committing topbar inline rename must restore focus so workspace shortcuts keep working.
    let mod_prefix = h.visual_cx.update(|_w, cx| {
        if cx.platform_info().os == OperatingSystem::Mac {
            "cmd"
        } else {
            "ctrl"
        }
    });

    h.visual_cx.simulate_keystrokes(&format!("{mod_prefix}-f"));
    h.visual_cx.run_until_parked();

    let active_chat_after_commit = h.active_chat_view();

    assert!(
        active_chat_after_commit.read_with(h.visual_cx, |p, _| p.is_find_open()),
        "FindInChat shortcut must still work immediately after committing topbar inline rename"
    );
    h.visual_cx.simulate_keystrokes("escape");
    h.visual_cx.run_until_parked();
    assert!(!active_chat_after_commit.read_with(h.visual_cx, |p, _| p.is_find_open()));

    // Default-titled chats must also keep and select the displayed fallback title on rename.
    let ws_id = chat.workspace_id.clone();

    store.update(h.visual_cx, |store, cx| {
        store
            .create_chat(Some(ws_id), None, None, cx)
            .expect("create default-titled chat")
    });

    h.visual_cx.run_until_parked();
    let default_title_bounds = h
        .bounds("breadcrumb-chat-title")
        .expect("default breadcrumb chat title bounds");

    h.visual_cx.simulate_event(MouseDownEvent {
        position: default_title_bounds.center(),
        modifiers: Modifiers::none(),
        button: MouseButton::Left,
        click_count: 2,
        first_mouse: false,
    });

    h.visual_cx.simulate_event(MouseUpEvent {
        position: default_title_bounds.center(),
        modifiers: Modifiers::none(),
        button: MouseButton::Left,
        click_count: 2,
    });

    h.visual_cx.run_until_parked();
    rename_input.read_with(h.visual_cx, |input, _| {
        assert_eq!(input.text(), "New Chat");
        assert_eq!(input.selected_text(), Some("New Chat"));
    });
    h.visual_cx.simulate_keystrokes("escape");
    h.visual_cx.run_until_parked();
    assert!(!topbar.read_with(h.visual_cx, |bar, _| bar.is_renaming()));

    // Canceling topbar inline rename with Escape must also preserve workspace shortcut focus.
    h.visual_cx.simulate_keystrokes(&format!("{mod_prefix}-f"));
    h.visual_cx.run_until_parked();

    let active_chat_after_cancel = h.active_chat_view();

    assert!(
        active_chat_after_cancel.read_with(h.visual_cx, |p, _| p.is_find_open()),
        "FindInChat shortcut must still work immediately after canceling topbar inline rename"
    );
    h.visual_cx.simulate_keystrokes("escape");
    h.visual_cx.run_until_parked();
}

#[gpui::test]
async fn popup_menu_buttons_toggle_switch_and_reopen_cleanly(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::new(cx);
    let store = h.store();
    let sidebar = h.view.read_with(h.visual_cx, |v, _| v.sidebar().clone());

    let (ws, chat_a, chat_b) = store.update(h.visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/niumadev-menus".to_string(),
                Some("Menus".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat_a = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Session Alpha".to_string()),
                cx,
            )
            .expect("create chat a");

        let chat_b = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Session Beta".to_string()),
                cx,
            )
            .expect("create chat b");

        (ws, chat_a, chat_b)
    });

    h.visual_cx.run_until_parked();
    let popover_exit_ms = OverlayMotion::POPOVER_EXIT_DURATION.as_millis() as u64 + 20;

    // 1. Topbar PopoverMenu: 1st click opens below trigger, 2nd click dismisses, 3rd re-opens.
    let more_trigger = h
        .bounds("topbar-more-menu-trigger")
        .expect("topbar more menu trigger");
    h.visual_cx
        .simulate_click(more_trigger.center(), Modifiers::none());
    h.visual_cx.run_until_parked();

    let rename_item = h
        .bounds("topbar-rename-chat")
        .expect("topbar menu must open on 1st click");
    assert!(
        rename_item.top() >= more_trigger.bottom(),
        "topbar menu must open below its trigger without overlapping it"
    );

    h.visual_cx
        .simulate_click(more_trigger.center(), Modifiers::none());
    let _ = h.step_frame(popover_exit_ms);
    assert!(
        h.bounds("topbar-rename-chat").is_none(),
        "2nd click on topbar more button must dismiss the open menu"
    );

    h.visual_cx
        .simulate_click(more_trigger.center(), Modifiers::none());
    h.visual_cx.run_until_parked();
    assert!(
        h.bounds("topbar-rename-chat").is_some(),
        "3rd click on topbar more button must re-open the menu"
    );

    // 2. Clicking a sidebar menu button while topbar menu is open switches directly to the new menu.
    let ws_more_bounds = h
        .bounds(&format!("ws-more:{}", ws.id.as_str()))
        .expect("workspace more button bounds");
    h.visual_cx
        .simulate_click(ws_more_bounds.center(), Modifiers::none());
    let _ = h.step_frame(popover_exit_ms);

    assert!(
        h.bounds("topbar-rename-chat").is_none(),
        "opening sidebar menu must dismiss the open topbar menu"
    );
    assert_eq!(
        sidebar.read_with(h.visual_cx, |s, _| s.test_open_workspace_menu_id()),
        Some(ws.id.clone())
    );
    assert!(!store.read_with(h.visual_cx, |s, _| s.is_workspace_collapsed(&ws.id)));

    // 3. Clicking the same workspace more button a 2nd time closes it without collapsing the workspace.
    h.visual_cx
        .simulate_click(ws_more_bounds.center(), Modifiers::none());
    h.visual_cx.run_until_parked();
    assert!(!sidebar.read_with(h.visual_cx, |s, _| s.is_context_menu_open()));
    assert!(!store.read_with(h.visual_cx, |s, _| s.is_workspace_collapsed(&ws.id)));

    // 4. Switching directly between two sidebar menu trigger buttons advances open_epoch cleanly.
    let ws_add_bounds = h
        .bounds(&format!("ws-add-chat:{}", ws.id.as_str()))
        .expect("workspace add-chat button bounds");
    h.visual_cx
        .simulate_click(ws_more_bounds.center(), Modifiers::none());
    h.visual_cx.run_until_parked();
    assert_eq!(
        sidebar.read_with(h.visual_cx, |s, _| s.test_open_workspace_menu_id()),
        Some(ws.id.clone())
    );

    let sidebar_epoch_a = sidebar.read_with(h.visual_cx, |s, _| s.context_menu_open_epoch());
    h.visual_cx
        .simulate_click(ws_add_bounds.center(), Modifiers::none());
    h.visual_cx.run_until_parked();
    assert_eq!(
        sidebar.read_with(h.visual_cx, |s, _| s.test_open_new_tab_menu_id()),
        Some(ws.id.clone())
    );

    let sidebar_epoch_b = sidebar.read_with(h.visual_cx, |s, _| s.context_menu_open_epoch());
    assert!(
        sidebar_epoch_b > sidebar_epoch_a,
        "switching between sidebar menus must advance open_epoch for a fresh enter transition"
    );

    // Clicking the same workspace add-chat button a 2nd time closes its menu.
    h.visual_cx
        .simulate_click(ws_add_bounds.center(), Modifiers::none());
    h.visual_cx.run_until_parked();
    assert!(!sidebar.read_with(h.visual_cx, |s, _| s.is_context_menu_open()));

    // 5. Right-clicking re-pops a fresh menu with a new open_epoch even on the exact same pixel,
    //    and right-clicking another chat switches the chat context menu cleanly.
    let chat_a_row = h
        .bounds(&format!("chat-row:{}", chat_a.chat_id.as_str()))
        .expect("chat A row bounds");
    let chat_b_row = h
        .bounds(&format!("chat-row:{}", chat_b.chat_id.as_str()))
        .expect("chat B row bounds");

    h.visual_cx
        .simulate_mouse_down(chat_a_row.center(), MouseButton::Right, Modifiers::none());
    h.visual_cx
        .simulate_mouse_up(chat_a_row.center(), MouseButton::Right, Modifiers::none());
    h.visual_cx.run_until_parked();
    let rc_epoch_1 = sidebar.read_with(h.visual_cx, |s, _| s.context_menu_open_epoch());

    assert_eq!(
        sidebar.read_with(h.visual_cx, |s, _| s.test_open_chat_menu_id()),
        Some(chat_a.chat_id.clone())
    );
    h.visual_cx
        .simulate_mouse_down(chat_a_row.center(), MouseButton::Right, Modifiers::none());
    h.visual_cx
        .simulate_mouse_up(chat_a_row.center(), MouseButton::Right, Modifiers::none());
    h.visual_cx.run_until_parked();
    let rc_epoch_2 = sidebar.read_with(h.visual_cx, |s, _| s.context_menu_open_epoch());
    assert!(sidebar.read_with(h.visual_cx, |s, _| s.is_context_menu_open()));
    assert!(rc_epoch_2 > rc_epoch_1);

    h.visual_cx
        .simulate_mouse_down(chat_b_row.center(), MouseButton::Right, Modifiers::none());
    h.visual_cx
        .simulate_mouse_up(chat_b_row.center(), MouseButton::Right, Modifiers::none());
    h.visual_cx.run_until_parked();
    let rc_epoch_3 = sidebar.read_with(h.visual_cx, |s, _| s.context_menu_open_epoch());
    assert_eq!(
        sidebar.read_with(h.visual_cx, |s, _| s.test_open_chat_menu_id()),
        Some(chat_b.chat_id.clone())
    );
    assert!(rc_epoch_3 > rc_epoch_2);

    // 6. Status bar PopoverMenu toggles open -> closed -> open cleanly above the gear button.
    let gear = h
        .bounds("status-bar-settings-trigger")
        .expect("status bar gear trigger bounds");
    h.visual_cx.simulate_click(gear.center(), Modifiers::none());
    h.visual_cx.run_until_parked();
    let popover_bounds = h
        .bounds("status-bar-popover")
        .expect("status bar popover must open on 1st click");
    assert!(
        popover_bounds.bottom() <= gear.top(),
        "status bar popover must attach above the gear trigger"
    );

    h.visual_cx.simulate_click(gear.center(), Modifiers::none());
    let _ = h.step_frame(popover_exit_ms);
    assert!(
        h.bounds("status-bar-popover").is_none(),
        "2nd click on status bar gear button must dismiss the popover"
    );
    h.visual_cx.simulate_click(gear.center(), Modifiers::none());
    h.visual_cx.run_until_parked();
    assert!(
        h.bounds("status-bar-popover").is_some(),
        "3rd click on status bar gear button must re-open the popover"
    );
}

#[gpui::test]
async fn status_bar_tracks_live_ttft_cache_hit_rate_and_exact_throughput(cx: &mut TestAppContext) {
    let ws_dir = TempDir::new().expect("ws dir");
    let (release_tx, release_rx) = oneshot::channel();
    let release_slot = Arc::new(Mutex::new(Some(release_rx)));

    let (factory, _handle) = ScriptedAgentClient::builder()
        .default_turn(move |_sub| {
            let release_slot = Arc::clone(&release_slot);

            TurnScript::custom(move |_sub, events_tx| {
                let release_rx = release_slot.lock().take();

                async move {
                    if let Some(rx) = release_rx {
                        let _ = rx.await;
                    }

                    let _ = events_tx.send(ClientEvent::main_transcript(
                        TranscriptEvent::AssistantTextDelta("Streaming first token ".to_string()),
                    ));
                    sleep(Duration::from_millis(60)).await;

                    let _ = events_tx.send(ClientEvent::main_transcript(
                        TranscriptEvent::AssistantTextDelta(
                            "and remaining response content.".to_string(),
                        ),
                    ));

                    let _ = events_tx.send(ClientEvent::TurnUsageMetrics(TurnUsageMetricsSample {
                        scope: TurnUsageMetricsScope::Turn,
                        call_id: None,
                        total_input_tokens: Some(10_000),
                        cached_read_tokens: Some(8_500),
                        cache_write_tokens: Some(500),
                        output_tokens: Some(120),
                        decode_ms: None,
                        cumulative_output_tokens: None,
                        thought_tokens: None,
                        api_ttft_ms: Some(340),
                    }));

                    Ok(PromptOutcome {
                        stop_reason: PromptStopReason::EndTurn,
                        usage: None,
                    })
                }
            })
        })
        .build_factory();

    let mut h = AppTestHarness::with_factory(factory, cx);
    h.wait_ready().await;

    let (_ws, chat) = h.create_workspace_and_chat(
        ws_dir.path(),
        Some("Metrics Lab"),
        Some(ProviderId::from("claude")),
        Some("Metrics Chat"),
    );

    let chat_view = h.active_chat_view();
    let status_bar = h.view.read_with(h.visual_cx, |v, cx| {
        v.workspace_view().read(cx).status_bar().clone()
    });

    // 1. Idle chat renders placeholder entries for all visible status bar items without pulsing.
    let initial_displays =
        status_bar.read_with(h.visual_cx, |bar, cx| bar.item_displays_for_test(cx));

    let initial_ttft = initial_displays
        .iter()
        .find(|(id, _)| *id == StatusBarItemId::Ttft)
        .map(|(_, d)| d.clone())
        .expect("ttft entry");

    let initial_cache = initial_displays
        .iter()
        .find(|(id, _)| *id == StatusBarItemId::CacheHitRate)
        .map(|(_, d)| d.clone())
        .expect("cache entry");

    let initial_tps = initial_displays
        .iter()
        .find(|(id, _)| *id == StatusBarItemId::TokensPerSec)
        .map(|(_, d)| d.clone())
        .expect("tps entry");

    assert_eq!(initial_ttft.label.as_ref(), "TTFT --");
    assert!(initial_ttft.is_placeholder);
    assert!(!initial_ttft.pulse);
    assert_eq!(initial_cache.label.as_ref(), "Cache --");
    assert!(initial_cache.is_placeholder);
    assert_eq!(initial_tps.label.as_ref(), "-- tok/s");
    assert!(initial_tps.is_placeholder);

    // 2. Submitting starts the turn; before first token arrives, TTFT enters pulsing waiting state.
    h.submit_prompt("Measure latency");

    wait_until(h.visual_cx, 80, 10, |visual_cx| {
        status_bar.read_with(visual_cx, |bar, cx| {
            bar.item_displays_for_test(cx)
                .into_iter()
                .find(|(id, _)| *id == StatusBarItemId::Ttft)
                .is_some_and(|(_, d)| d.pulse)
        })
    })
    .await;

    let waiting_ttft = status_bar
        .read_with(h.visual_cx, |bar, cx| {
            bar.item_displays_for_test(cx)
                .into_iter()
                .find(|(id, _)| *id == StatusBarItemId::Ttft)
                .map(|(_, d)| d)
        })
        .expect("waiting ttft");
    assert_eq!(waiting_ttft.label.as_ref(), "TTFT --");
    assert!(waiting_ttft.pulse);

    // 3. Release stream and usage sample; settled StatusBar reflects TTFT, Cache %, exact tok/s.
    let _ = release_tx.send(());

    wait_until(h.visual_cx, 100, 15, |visual_cx| {
        chat_view.read_with(visual_cx, |pane, _| {
            pane.slots().phase == ChatPhase::Ready
                && pane
                    .slots()
                    .turn_metrics
                    .as_ref()
                    .is_some_and(|m| !m.streaming && m.cache_hit_rate.is_some())
        })
    })
    .await;

    let settled_displays =
        status_bar.read_with(h.visual_cx, |bar, cx| bar.item_displays_for_test(cx));

    let settled_ttft = settled_displays
        .iter()
        .find(|(id, _)| *id == StatusBarItemId::Ttft)
        .map(|(_, d)| d.clone())
        .expect("settled ttft");

    let settled_cache = settled_displays
        .iter()
        .find(|(id, _)| *id == StatusBarItemId::CacheHitRate)
        .map(|(_, d)| d.clone())
        .expect("settled cache");

    let settled_tps = settled_displays
        .iter()
        .find(|(id, _)| *id == StatusBarItemId::TokensPerSec)
        .map(|(_, d)| d.clone())
        .expect("settled tps");

    assert!(!settled_ttft.is_placeholder);
    assert!(!settled_ttft.pulse);
    assert!(settled_ttft.tooltip.contains("API: 340ms"));

    assert_eq!(settled_cache.label.as_ref(), "Cache 85%");
    assert!(!settled_cache.is_placeholder);
    assert!(settled_cache.tooltip.contains("8,500 / 10,000"));
    assert!(settled_cache.tooltip.contains("500 written"));

    assert!(!settled_tps.is_placeholder);
    assert!(!settled_tps.label.starts_with('~'));
    assert!(settled_tps.tooltip.contains("120 tokens"));
    let settled_metrics = status_bar
        .read_with(h.visual_cx, |bar, _| bar.metrics_for_test().cloned())
        .expect("settled status bar metrics");
    assert!(!settled_metrics.streaming);
    assert_eq!(settled_metrics.api_ttft_ms, Some(340));
    assert_eq!(settled_metrics.cache_hit_rate, Some(0.85));
    assert_eq!(settled_metrics.output_tokens, Some(120));
    assert!(!settled_metrics.tokens_per_sec_estimated);

    // 4. Persisted metrics survive reload from SQLite backend_meta.
    let reloaded = h
        .runtime
        .rehydrate_state_for_test()
        .await
        .expect("hydrate initial state")
        .chats
        .into_iter()
        .find(|record| record.chat_id == chat.chat_id)
        .expect("persisted chat record");
    let cached_metrics = parse_cached_turn_metrics(&reloaded.backend_meta)
        .expect("persisted lastTurnMetrics in backend_meta");

    assert_eq!(cached_metrics.cache_hit_rate, Some(0.85));
    assert_eq!(cached_metrics.output_tokens, Some(120));
    assert_eq!(cached_metrics.api_ttft_ms, Some(340));
    assert!(!cached_metrics.streaming);
}

#[gpui::test]
async fn window_bounds_close_guard_and_dont_ask_again_roundtrip(cx: &mut TestAppContext) {
    // 1. Window bounds resolution clamps minimums, preserves maximized state, and rejects off-screen rects.
    let display = Bounds::new(point(px(0.0), px(0.0)), size(px(1920.0), px(1080.0)));
    let fallback = Bounds::new(point(px(370.0), px(160.0)), size(px(1180.0), px(760.0)));

    let restored = resolve_window_bounds(
        Some(PersistedWindowBounds {
            x: 120,
            y: 80,
            width: 1400,
            height: 900,
            maximized: true,
        }),
        &[display],
        fallback,
    );

    assert_eq!(
        restored,
        WindowBounds::Maximized(Bounds::new(
            point(px(120.0), px(80.0)),
            size(px(1400.0), px(900.0)),
        ))
    );

    let clamped = resolve_window_bounds(
        Some(PersistedWindowBounds {
            x: 40,
            y: 40,
            width: 300,
            height: 200,
            maximized: false,
        }),
        &[display],
        fallback,
    );

    assert_eq!(
        clamped,
        WindowBounds::Windowed(Bounds::new(
            point(px(40.0), px(40.0)),
            size(px(MIN_WINDOW_WIDTH), px(MIN_WINDOW_HEIGHT)),
        ))
    );

    let offscreen = resolve_window_bounds(
        Some(PersistedWindowBounds {
            x: 4200,
            y: 120,
            width: 1200,
            height: 800,
            maximized: false,
        }),
        &[display],
        fallback,
    );
    assert_eq!(offscreen, WindowBounds::Windowed(fallback));

    // 2. Persistent window bounds, "Don't ask again", and window close guard.
    let mut h = AppTestHarness::disk(cx);
    let store = h.store();
    let overlays = h.overlays();

    let saved = PersistedWindowBounds {
        x: 160,
        y: 90,
        width: 1320,
        height: 840,
        maximized: false,
    };

    store.update(h.visual_cx, |s, _| {
        s.set_window_bounds(saved);
    });
    h.runtime.flush_db().await;
    let reopened = AppRuntime::open_at(h.temp_dir.path().to_path_buf()).expect("reopen bridge");
    assert_eq!(reopened.load_saved_window_bounds(), Some(saved));

    let chat = store.update(h.visual_cx, |s, cx| {
        let ws = s
            .add_workspace(
                "/tmp/niumadev-close-guard".to_string(),
                Some("GuardWs".to_string()),
                cx,
            )
            .expect("add workspace");

        s.create_chat(Some(ws.id), None, Some("Guarded".to_string()), cx)
            .expect("create chat")
    });

    h.visual_cx.run_until_parked();

    // Busy chat blocks window close/quit with a Warning confirm dialog and no "Don't ask again" checkbox.
    store.update(h.visual_cx, |s, cx| {
        s.update_chat_phase(&chat.chat_id, ChatPhase::Prompting, cx);
    });
    h.visual_cx.run_until_parked();
    h.view.update_in(h.visual_cx, |main_view, window, cx| {
        main_view.request_window_close(true, window, cx);
    });
    h.visual_cx.run_until_parked();

    assert!(overlays.read_with(h.visual_cx, |o, _| o.is_confirm_open()));
    assert!(h.bounds("confirm-tone-icon:confirm-close-window").is_some());
    assert!(
        h.bounds("confirm-checkbox:confirm-close-window").is_none(),
        "busy close-window prompt must not offer Don't ask again"
    );

    h.click("confirm-cancel:confirm-close-window");

    // Idle chat with confirm_before_close_window enabled offers "Don't ask again".
    store.update(h.visual_cx, |s, cx| {
        s.update_chat_phase(&chat.chat_id, ChatPhase::Ready, cx);
        s.update_prefs(|p| p.confirm_before_close_window = Some(true), cx);
    });
    h.visual_cx.run_until_parked();
    h.view.update_in(h.visual_cx, |main_view, window, cx| {
        main_view.request_window_close(false, window, cx);
    });
    h.visual_cx.run_until_parked();

    assert!(
        h.bounds("confirm-checkbox:confirm-close-window").is_some(),
        "idle close-window prompt must offer Don't ask again"
    );

    h.click("confirm-cancel:confirm-close-window");

    // Close Tab with "Don't ask again" checked disables confirm_before_close_tab upon confirmation.
    store.update(h.visual_cx, |s, cx| {
        s.update_prefs(|p| p.confirm_before_close_tab = Some(true), cx);
    });
    h.visual_cx.run_until_parked();
    overlays.update(h.visual_cx, |o, cx| {
        o.confirm_close_chat(chat.chat_id.clone(), "Guarded".to_string(), false, cx);
    });
    h.visual_cx.run_until_parked();
    h.click("confirm-checkbox:confirm-close-chat");
    h.click("confirm-ok:confirm-close-chat");

    store.read_with(h.visual_cx, |s, _| {
        assert!(s.chats().is_empty());
        assert!(
            !s.preferences().confirm_before_close_tab,
            "checking Don't ask again on Close Tab must disable future tab close prompts"
        );
    });
}

#[gpui::test]
async fn system_locale_detection_and_three_way_selector_roundtrip(cx: &mut TestAppContext) {
    assert_eq!(parse_locale_tag("zh-CN"), ResolvedLocale::ZhCn);
    assert_eq!(parse_locale_tag("zh_Hans_CN.UTF-8"), ResolvedLocale::ZhCn);
    assert_eq!(parse_locale_tag("zh-TW"), ResolvedLocale::ZhCn);
    assert_eq!(parse_locale_tag("zh"), ResolvedLocale::ZhCn);
    assert_eq!(parse_locale_tag("en-US"), ResolvedLocale::En);
    assert_eq!(parse_locale_tag("en_GB.UTF-8"), ResolvedLocale::En);
    assert_eq!(parse_locale_tag("ja-JP"), ResolvedLocale::En);
    assert_eq!(parse_locale_tag(""), ResolvedLocale::En);
    let _os_locale = detect_os_system_locale();

    let mut h = AppTestHarness::new(cx);
    let store = h.store();
    store.update(h.visual_cx, |s, cx| {
        s.set_system_locale_for_test(ResolvedLocale::ZhCn, cx);
    });
    h.visual_cx.run_until_parked();
    assert_eq!(
        h.visual_cx.update(|_window, cx| cx.ui_locale()),
        ResolvedLocale::ZhCn
    );

    store.update(h.visual_cx, |s, cx| {
        s.update_prefs(|p| p.locale = Some(LocalePreference::En), cx);
    });
    h.visual_cx.run_until_parked();
    assert_eq!(
        h.visual_cx.update(|_window, cx| cx.ui_locale()),
        ResolvedLocale::En
    );

    store.update(h.visual_cx, |s, cx| {
        s.update_prefs(|p| p.locale = Some(LocalePreference::System), cx);
    });
    h.visual_cx.run_until_parked();
    assert_eq!(
        h.visual_cx.update(|_window, cx| cx.ui_locale()),
        ResolvedLocale::ZhCn
    );
}

#[gpui::test]
async fn background_subagent_approval_notification_includes_subagent_label_prefix(
    cx: &mut TestAppContext,
) {
    use nmd_chat::host_events::{HostAttentionEvent, HostAttentionType, HostEvent};

    use crate::notifications::{DesktopNotification, DesktopNotificationType};

    let mut h = AppTestHarness::new(cx);
    let captured = Arc::new(Mutex::new(Vec::<DesktopNotification>::new()));
    let sink = Arc::clone(&captured);
    let store = h.store();

    let (ws_id, bg_chat_id) = store.update(h.visual_cx, |store, cx| {
        store.set_notification_sink_for_test(Some(Rc::new(move |note| {
            sink.lock().push(note);
        })));

        let ws = store
            .add_workspace(
                "/tmp/notif-subagent".to_string(),
                Some("Repo".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat_a = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Background Chat".to_string()),
                cx,
            )
            .expect("chat a");

        let _chat_b = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Foreground Chat".to_string()),
                cx,
            )
            .expect("chat b");

        (ws.id, chat_a.chat_id)
    });

    h.visual_cx.run_until_parked();

    store.update(h.visual_cx, |store, cx| {
        store.update_chat_phase_with_approval_subagent(
            &bg_chat_id,
            ChatPhase::AwaitingPermission,
            Some("Codebase Explorer"),
            cx,
        );

        store.handle_host_event(
            HostEvent::Attention(Box::new(HostAttentionEvent {
                chat_id: bg_chat_id.clone(),
                workspace_id: ws_id,
                chat_title: "Background Chat".to_string(),
                ty: HostAttentionType::ApprovalNeeded,
                title: "Background Chat · Approval needed".to_string(),
                body: "Run grep".to_string(),
                at_ms: 1,
            })),
            cx,
        );
    });

    let notes = captured.lock().clone();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].ty, DesktopNotificationType::ApprovalNeeded);
    assert!(
        notes[0].body.starts_with("[Codebase Explorer] "),
        "subagent approval notification body must include [subagent_label] prefix, got: {}",
        notes[0].body
    );
}

#[gpui::test]
async fn chat_tab_updated_at_tracks_user_messages_and_agent_replies_across_turns(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::builder().raw().mount(cx);
    h.wait_ready().await;
    let store = h.store();
    let dir_path = h.temp_dir.path().to_path_buf();

    let (_ws, chat) =
        h.create_workspace_and_chat(&dir_path, Some("Recency"), None, Some("Dynamic Timestamp"));
    let chat_view = h.active_chat_view();

    let base_ts = chat.updated_at_ms;
    let t_user_1 = base_ts + 120_000;
    let t_reply_1 = base_ts + 125_000;
    let t_turn_1 = base_ts + 130_000;
    let t_user_2 = base_ts + 600_000;
    let t_reply_2 = base_ts + 605_000;
    let t_turn_2 = base_ts + 620_000;

    let read_sidebar_updated_at = |cx: &mut VisualTestContext| {
        store.read_with(cx, |s, _| {
            s.sidebar_slice()
                .chats
                .into_iter()
                .find(|entry| entry.chat_id == chat.chat_id)
                .expect("chat present in sidebar slice")
                .updated_at_ms
        })
    };

    // Turn 1: user message -> assistant reply -> settled turn.
    chat_view.update(h.visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat.chat_id.clone(),
                from_revision: 0,
                to_revision: 1,
                ops: vec![
                    ViewOp::SpliceItems {
                        from_index: 0,
                        delete_count: 0,
                        items: vec![TranscriptItem::UserMessage(Box::new(UserMessageItem {
                            id: TranscriptItemId::from("u-1"),
                            turn: 1,
                            text: "First prompt".to_string(),
                            attachments: Vec::new(),
                            references: None,
                            async_question_replies: None,
                            created_at_ms: t_user_1,
                        }))],
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::ActiveTurnStartedAtMs(Some(t_user_1)),
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Phase(ChatPhase::Prompting),
                    },
                ],
            }],
            cx,
        );
    });

    h.visual_cx.run_until_parked();
    assert_eq!(read_sidebar_updated_at(h.visual_cx), t_user_1);

    chat_view.update(h.visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat.chat_id.clone(),
                from_revision: 1,
                to_revision: 2,
                ops: vec![
                    ViewOp::SpliceItems {
                        from_index: 1,
                        delete_count: 0,
                        items: vec![
                            TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                                id: TranscriptItemId::from("a-1"),
                                turn: 1,
                                text: "First reply".to_string(),
                                images: None,
                                async_questions: None,
                                streaming: false,
                                created_at_ms: t_reply_1,
                            })),
                            TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
                                id: TranscriptItemId::from("ts-1"),
                                turn: 1,
                                status: TurnOutcome::Completed,
                                started_at_ms: t_user_1,
                                ended_at_ms: t_turn_1,
                                duration_ms: t_turn_1 - t_user_1,
                                plan: None,
                                created_at_ms: t_turn_1,
                            })),
                        ],
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::LastModelActivityAtMs(Some(t_turn_1)),
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Phase(ChatPhase::Ready),
                    },
                ],
            }],
            cx,
        );
    });

    h.visual_cx.run_until_parked();
    assert_eq!(read_sidebar_updated_at(h.visual_cx), t_turn_1);

    // Turn 2: user follow-up -> streaming assistant reply -> settled turn.
    chat_view.update(h.visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat.chat_id.clone(),
                from_revision: 2,
                to_revision: 3,
                ops: vec![
                    ViewOp::SpliceItems {
                        from_index: 3,
                        delete_count: 0,
                        items: vec![TranscriptItem::UserMessage(Box::new(UserMessageItem {
                            id: TranscriptItemId::from("u-2"),
                            turn: 2,
                            text: "Second prompt".to_string(),
                            attachments: Vec::new(),
                            references: None,
                            async_question_replies: None,
                            created_at_ms: t_user_2,
                        }))],
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::ActiveTurnStartedAtMs(Some(t_user_2)),
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Phase(ChatPhase::Prompting),
                    },
                ],
            }],
            cx,
        );
    });

    h.visual_cx.run_until_parked();
    assert_eq!(read_sidebar_updated_at(h.visual_cx), t_user_2);

    chat_view.update(h.visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat.chat_id.clone(),
                from_revision: 3,
                to_revision: 4,
                ops: vec![ViewOp::SpliceItems {
                    from_index: 4,
                    delete_count: 0,
                    items: vec![TranscriptItem::AssistantMessage(Box::new(
                        AssistantMessageItem {
                            id: TranscriptItemId::from("a-2"),
                            turn: 2,
                            text: "Streaming".to_string(),
                            images: None,
                            async_questions: None,
                            streaming: true,
                            created_at_ms: t_reply_2,
                        },
                    ))],
                }],
            }],
            cx,
        );
    });

    h.visual_cx.run_until_parked();
    assert_eq!(read_sidebar_updated_at(h.visual_cx), t_reply_2);
    let sidebar_before_stream = h
        .view
        .read_with(h.visual_cx, |v, cx| v.sidebar_render_count(cx));

    chat_view.update(h.visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat.chat_id.clone(),
                from_revision: 4,
                to_revision: 5,
                ops: vec![ViewOp::AppendText {
                    item_id: TranscriptItemId::from("a-2"),
                    delta: " chunk".to_string(),
                }],
            }],
            cx,
        );
    });

    h.visual_cx.run_until_parked();
    let sidebar_after_stream = h
        .view
        .read_with(h.visual_cx, |v, cx| v.sidebar_render_count(cx));
    assert_eq!(
        sidebar_after_stream, sidebar_before_stream,
        "streaming AppendText chunks must not redraw SidebarView"
    );

    chat_view.update(h.visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat.chat_id.clone(),
                from_revision: 5,
                to_revision: 6,
                ops: vec![
                    ViewOp::SetStreaming {
                        item_id: TranscriptItemId::from("a-2"),
                        streaming: false,
                    },
                    ViewOp::SpliceItems {
                        from_index: 5,
                        delete_count: 0,
                        items: vec![TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
                            id: TranscriptItemId::from("ts-2"),
                            turn: 2,
                            status: TurnOutcome::Completed,
                            started_at_ms: t_user_2,
                            ended_at_ms: t_turn_2,
                            duration_ms: t_turn_2 - t_user_2,
                            plan: None,
                            created_at_ms: t_turn_2,
                        }))],
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::LastModelActivityAtMs(Some(t_turn_2)),
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Phase(ChatPhase::Ready),
                    },
                ],
            }],
            cx,
        );
    });

    h.visual_cx.run_until_parked();
    assert_eq!(read_sidebar_updated_at(h.visual_cx), t_turn_2);

    // Relative-time timer refreshes SidebarView when the bucket boundary arrives.
    let sidebar_before_tick = h
        .view
        .read_with(h.visual_cx, |v, cx| v.sidebar_render_count(cx));
    h.visual_cx
        .background_executor
        .advance_clock(Duration::from_secs(65));
    h.visual_cx.run_until_parked();

    let sidebar_after_tick = h
        .view
        .read_with(h.visual_cx, |v, cx| v.sidebar_render_count(cx));
    assert!(
        sidebar_after_tick > sidebar_before_tick,
        "SidebarView must redraw when the relative-time bucket rollover timer fires"
    );
}

#[gpui::test]
async fn background_harness_error_marks_unread_and_clears_when_viewed(cx: &mut TestAppContext) {
    use nmd_chat::host_events::{HostAttentionEvent, HostAttentionType, HostEvent};

    let mut h = AppTestHarness::builder().raw().mount(cx);
    let store = h.store();

    let (ws_id, bg_chat, active_chat) = store.update(h.visual_cx, |store, cx| {
        store.set_window_visible(true, cx);
        store.set_window_active(true, cx);

        let ws = store
            .add_workspace(
                "/tmp/error-unread-ws".to_string(),
                Some("ErrorUnreadWS".to_string()),
                cx,
            )
            .expect("add workspace");

        let bg = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Background Chat".to_string()),
                cx,
            )
            .expect("create bg chat");

        let active = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Foreground Chat".to_string()),
                cx,
            )
            .expect("create active chat");

        (ws.id, bg, active)
    });

    h.visual_cx.run_until_parked();

    let unread_of = |chat_id: &ChatId, cx: &VisualTestContext| {
        store
            .read_with(cx, |store, _| {
                store
                    .chats()
                    .iter()
                    .find(|chat| &chat.chat_id == chat_id)
                    .map(|chat| chat.activity.has_unread)
            })
            .expect("chat exists")
    };

    let emit_failed = |chat_id: &ChatId, title: &str| {
        HostEvent::Attention(Box::new(HostAttentionEvent {
            chat_id: chat_id.clone(),
            workspace_id: ws_id.clone(),
            chat_title: title.to_string(),
            ty: HostAttentionType::TurnFailed,
            title: format!("{title} · Failed"),
            body: "Harness error".to_string(),
            at_ms: 1,
        }))
    };

    // Foreground error while viewing the active tab stays read.
    store.update(h.visual_cx, |store, cx| {
        store.handle_host_event(emit_failed(&active_chat.chat_id, "Foreground Chat"), cx);
    });
    assert!(!unread_of(&active_chat.chat_id, h.visual_cx));

    // Background chat error marks unread (blue dot) and clears when selected.
    store.update(h.visual_cx, |store, cx| {
        store.handle_host_event(emit_failed(&bg_chat.chat_id, "Background Chat"), cx);
    });
    assert!(unread_of(&bg_chat.chat_id, h.visual_cx));
    store.update(h.visual_cx, |store, cx| {
        store.select_chat(&bg_chat.chat_id, cx);
    });
    assert!(!unread_of(&bg_chat.chat_id, h.visual_cx));

    // Error during startup on a background tab also marks unread.
    store.update(h.visual_cx, |store, cx| {
        store.handle_host_event(emit_failed(&active_chat.chat_id, "Foreground Chat"), cx);
    });
    assert!(unread_of(&active_chat.chat_id, h.visual_cx));

    // Unfocused foreground tab error marks unread and clears on window focus.
    store.update(h.visual_cx, |store, cx| {
        store.set_window_active(false, cx);
        store.handle_host_event(emit_failed(&bg_chat.chat_id, "Background Chat"), cx);
    });

    assert!(unread_of(&bg_chat.chat_id, h.visual_cx));
    store.update(h.visual_cx, |store, cx| {
        store.set_window_active(true, cx);
    });
    assert!(!unread_of(&bg_chat.chat_id, h.visual_cx));
}
