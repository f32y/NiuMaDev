use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui::{Entity, TestAppContext, VisualTestContext};
use nmd_app_core::MAX_CACHED_BACKGROUND_VIEWS;
use nmd_base::id::ProviderId;
use nmd_chat::agent_client::{ClientCapabilities, InitializeOutcome};
use nmd_chat::test_support::{ScriptedAgentClient, ScriptedAgentFactoryExt, TurnScript};
use nmd_chat_ui::PreparedRow;
use nmd_protocol::chat::ChatPhase;
use nmd_protocol::workspace::ChatLifecycle;
use nmd_storage::preferences::StatusBarItemId;
use tempfile::TempDir;
use tokio::sync::Notify;

use super::super::test_support::{AppTestHarness, pump_until, wait_until};
use super::helpers::mock_streaming_factory;
use crate::views::MainView;

#[gpui::test]
async fn live_runtime_streaming_turn_and_lru_view_eviction(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::builder()
        .raw()
        .with_factory(mock_streaming_factory())
        .mount_ready(cx)
        .await;

    let store = h.store();
    assert!(store.read_with(h.visual_cx, |s, _| s.runtime_ready()));

    let (ws, _chat) = h.create_workspace_and_chat(
        Path::new("/tmp/e2e-repo"),
        Some("E2E"),
        None,
        Some("Live Turn"),
    );

    h.submit_prompt("Please update lib.rs");

    // Wait for mock turn stream + TurnFooter diff summary to arrive in ChatView.
    let chat_view = h.active_chat_view();
    h.wait_turn_footers(1).await;

    let has_expected_rows = chat_view.read_with(h.visual_cx, |pane, _| {
        let rows = pane.rows();
        let has_user = rows
            .iter()
            .any(|row| matches!(row.as_ref(), PreparedRow::UserMessage(_)));
        let has_work = rows
            .iter()
            .any(|row| matches!(row.as_ref(), PreparedRow::WorkGroup(_)));
        let has_assistant = rows
            .iter()
            .any(|row| matches!(row.as_ref(), PreparedRow::AssistantMarkdown(_)));

        let has_diff_footer = rows.iter().any(|row| {
            matches!(
                row.as_ref(),
                PreparedRow::TurnFooter(footer) if footer.diff_files.len() == 1 && footer.total_added == 2
            )
        });

        has_user && has_work && has_assistant && has_diff_footer
    });

    assert!(
        has_expected_rows,
        "expected UserMessage, WorkGroup, AssistantMarkdown, and TurnFooter with diff counts"
    );

    // Toggle status bar preference item and verify store state updates cleanly.
    store.update(h.visual_cx, |store, cx| {
        store.toggle_status_bar_item(StatusBarItemId::Ttft, cx);

        let ttft_visible = store
            .preferences()
            .status_bar_items
            .iter()
            .find(|item| item.id == StatusBarItemId::Ttft)
            .is_some_and(|item| item.visible);
        assert!(!ttft_visible);
    });

    // Creating more than MAX_CACHED_BACKGROUND_VIEWS chats evicts oldest cached panes.
    for idx in 0..8 {
        let _ = h.create_chat(&ws.id, None, Some(&format!("Extra Chat {idx}")));
    }

    let cached_count = h.view.read_with(h.visual_cx, |v, cx| {
        v.workspace_view().read(cx).cached_chat_count()
    });
    assert!(
        cached_count <= MAX_CACHED_BACKGROUND_VIEWS,
        "cached chat panes ({cached_count}) must not exceed MAX_CACHED_BACKGROUND_VIEWS"
    );
}

#[gpui::test]
async fn hibernated_chat_persists_across_restart_closes_and_resumes_with_background_warmup(
    cx: &mut TestAppContext,
) {
    // Part 1: Hibernated flag persists in SQLite `sessions.hibernated` across restart,
    // and the Hibernated card's Close Tab button honors `confirm_before_close_tab`.
    let (persist_dir, ws_id, chat_a_id) = {
        let mut h = AppTestHarness::disk(cx);

        let (ws, chat_a) = h.update_store(|s, cx| {
            let ws = s
                .add_workspace(
                    "/tmp/niumadev-hib-persist".to_string(),
                    Some("PersistWs".to_string()),
                    cx,
                )
                .expect("add workspace");

            let chat_a = s
                .create_chat(Some(ws.id.clone()), None, Some("Sleeping".to_string()), cx)
                .expect("create chat a");
            let chat_b = s
                .create_chat(Some(ws.id.clone()), None, Some("Awake".to_string()), cx)
                .expect("create chat b");
            s.ensure_chat_persisted(&chat_a.chat_id);
            s.ensure_chat_persisted(&chat_b.chat_id);

            s.select_chat(&chat_a.chat_id, cx);
            s.hibernate_chat(&chat_a.chat_id, cx);

            (ws, chat_a)
        });

        h.park();
        assert!(h.bounds("hibernated-chat-card").is_some());
        assert!(h.bounds("hibernated-resume-btn").is_some());
        assert!(h.bounds("hibernated-close-btn").is_some());
        let dir = h.shutdown_for_restart().await;

        (dir, ws.id, chat_a.chat_id)
    };

    // Reopen from the same SQLite directory to simulate an app restart.
    {
        let mut h = AppTestHarness::builder().reopen_dir(persist_dir).mount(cx);
        let overlays = h.overlays();

        h.read_store(|s, _| {
            let active = s.active_chat().expect("restored active chat");
            assert_eq!(active.chat_id, chat_a_id);
            assert!(
                active.hibernated,
                "hibernated flag must survive restart via sessions table"
            );
            assert!(!s.background_views().contains(&chat_a_id));
        });

        assert!(
            h.bounds("hibernated-chat-card").is_some(),
            "reopened hibernated chat must render hibernated card"
        );

        // Close Tab button respects confirm_before_close_tab.
        h.update_store(|s, cx| {
            s.update_prefs(|p| p.confirm_before_close_tab = Some(true), cx);
        });
        h.park();
        h.click("hibernated-close-btn");
        assert!(overlays.read_with(h.visual_cx, |o, _| o.is_confirm_open()));

        h.click("confirm-ok:confirm-close-chat");

        h.read_store(|s, _| {
            assert!(!s.chats().iter().any(|c| c.chat_id == chat_a_id));
        });

        let history = h
            .runtime
            .list_workspace_chat_history(&ws_id)
            .await
            .expect("history records");

        let closed = history
            .iter()
            .find(|r| r.chat_id == chat_a_id)
            .expect("closed chat preserved in history");

        assert_eq!(closed.lifecycle, ChatLifecycle::Closed);
        assert!(!closed.hibernated);
    }

    // Part 2: Resuming immediately loads persisted messages, kicks off background harness startup
    // without a resuming spinner, and sending while starting shows `Starting` while reusing the
    // single in-flight harness startup.
    let ws_dir = TempDir::new().expect("warm ws dir");
    let pause_next = Arc::new(AtomicBool::new(false));
    let startup_barrier = Arc::new(Notify::new());
    let paused_in_init = Arc::new(AtomicBool::new(false));
    let pause_next_cb = Arc::clone(&pause_next);
    let barrier_cb = Arc::clone(&startup_barrier);
    let paused_cb = Arc::clone(&paused_in_init);

    let (factory, warm_handle) = ScriptedAgentClient::builder()
        .on_initialize_async(move || {
            let should_pause = pause_next_cb.load(Ordering::SeqCst);
            let barrier = Arc::clone(&barrier_cb);
            let paused = Arc::clone(&paused_cb);

            async move {
                if should_pause {
                    paused.store(true, Ordering::SeqCst);
                    barrier.notified().await;
                }

                Ok(InitializeOutcome {
                    capabilities: ClientCapabilities {
                        supports_resume: true,
                        ..ClientCapabilities::default()
                    },
                    agent_name: Some("Warm Test".to_string()),
                    agent_version: Some("1.0".to_string()),
                })
            }
        })
        .default_turn(|sub| TurnScript::Reply(format!("Echo: {}", sub.text)))
        .build_factory();

    let mut h = AppTestHarness::builder()
        .raw()
        .without_app_init()
        .with_factory(factory)
        .mount_ready(cx)
        .await;

    let runtime = h.runtime.chat_runtime().expect("runtime started");

    let (_ws, chat) = h.create_workspace_and_chat(
        ws_dir.path(),
        Some("WarmWs"),
        Some(ProviderId::from("codex")),
        Some("Warm Resume"),
    );

    // Complete turn 1 so we have persisted messages to verify upon resume.
    h.submit_prompt("First turn before sleep");

    let active_items_len = |vcx: &mut VisualTestContext, view: &Entity<MainView>| {
        view.read_with(vcx, |v, cx| {
            v.workspace_view()
                .read(cx)
                .active_chat_pane()
                .map_or(0, |pane| pane.read(cx).items().len())
        })
    };

    let view = h.view.clone();
    wait_until(h.visual_cx, 120, 10, |vcx| {
        active_items_len(vcx, &view) >= 2
    })
    .await;
    assert_eq!(warm_handle.spawn_count(), 1);

    // Hibernate and verify ActiveChat is evicted from ChatRuntime memory.
    h.update_store(|s, cx| s.hibernate_chat(&chat.chat_id, cx));
    wait_until(h.visual_cx, 80, 10, |_| {
        runtime.get_active_chat(&chat.chat_id).is_none()
    })
    .await;
    assert!(
        runtime.get_active_chat(&chat.chat_id).is_none(),
        "hibernating must evict ActiveChat from ChatRuntime"
    );
    assert!(h.bounds("hibernated-chat-card").is_some());

    // Pause the next harness spawn so we can observe immediate message hydration and
    // concurrent prompt submission while background warm-up is still in flight.
    pause_next.store(true, Ordering::SeqCst);
    h.click("hibernated-resume-btn");

    // Immediately after clicking Resume (while harness initialize is still blocked):
    // 1. Hibernated card is gone (no resuming spinner).
    // 2. Persisted turn 1 messages are already loaded in ChatView.
    assert!(h.bounds("hibernated-chat-card").is_none());

    assert!(
        pump_until(h.visual_cx, |vcx| active_items_len(vcx, &view) >= 2).await,
        "resumed chat must load persisted messages from SQLite while harness warms up"
    );

    let loaded_count = active_items_len(h.visual_cx, &view);
    assert!(
        loaded_count >= 2,
        "resumed chat must immediately load persisted messages, got {loaded_count}"
    );

    // Wait for background warm-up to enter initialize().
    wait_until(h.visual_cx, 80, 10, |_| {
        paused_in_init.load(Ordering::SeqCst)
    })
    .await;
    assert!(
        paused_in_init.load(Ordering::SeqCst),
        "resuming must start the harness in the background"
    );
    assert_eq!(warm_handle.spawn_count(), 2);

    // Send a prompt while background warm-up is still blocked -> shows Starting just like a new tab.
    h.submit_prompt("Second turn while warming");
    h.park();
    let phase_while_starting = h.read_store(|s, _| s.active_chat().map(|entry| entry.phase));

    assert_eq!(
        phase_while_starting,
        Some(ChatPhase::Starting),
        "sending while resumed harness is still starting must enter Starting phase"
    );

    // Release the background startup barrier -> turn 2 finishes using the SAME warmed harness.
    startup_barrier.notify_waiters();

    wait_until(h.visual_cx, 120, 10, |vcx| {
        active_items_len(vcx, &view) >= 4
    })
    .await;

    assert_eq!(
        warm_handle.spawn_count(),
        2,
        "sending while background warm-up is in flight must reuse the single starting harness"
    );

    let final_items = active_items_len(h.visual_cx, &view);
    assert!(
        final_items >= 4,
        "turn 2 must complete after background harness finishes starting, got {final_items}"
    );
}

#[gpui::test]
async fn create_local_chat_defers_sqlite_persistence_until_session_or_dependent_write(
    cx: &mut TestAppContext,
) {
    let ws_dir = TempDir::new().expect("workspace dir");
    let mut h = AppTestHarness::builder()
        .with_factory(mock_streaming_factory())
        .mount_ready(cx)
        .await;
    let store = h.store();

    let ws = h.add_workspace(ws_dir.path(), Some("LazyPersist"));
    let chat_close = h.create_chat(&ws.id, None, None);
    let chat_drawer = h.create_chat(&ws.id, None, None);
    let chat_send = h.create_chat(&ws.id, None, None);

    // 1. Newly created empty local chats must NOT write any rows into SQLite `chats`.
    assert!(
        h.runtime
            .list_workspace_chat_history(&ws.id)
            .await
            .expect("history before writes")
            .is_empty(),
        "create_local_chat must not immediately insert a row into SQLite"
    );

    // 2. Metadata mutations (rename, pin, hibernate/resume) stay in memory without creating a DB row.
    store.update(h.visual_cx, |store, cx| {
        store
            .rename_chat(&chat_send.chat_id, Some("Draft Custom Title"), cx)
            .expect("rename unpersisted chat");
        store
            .set_chat_pinned(&chat_send.chat_id, true, cx)
            .expect("pin unpersisted chat");
        store.hibernate_chat(&chat_close.chat_id, cx);
        store.resume_chat(&chat_close.chat_id, cx);
    });

    h.park();

    assert!(
        h.runtime
            .list_workspace_chat_history(&ws.id)
            .await
            .expect("history after metadata mutations")
            .is_empty(),
        "metadata mutations on an empty local chat must not create a SQLite row"
    );

    // 3. Closing an unpersisted empty chat removes it from memory without touching SQLite.
    store.update(h.visual_cx, |store, cx| {
        store
            .close_chat_tab(&chat_close.chat_id, cx)
            .expect("close unpersisted chat");
    });

    h.park();

    assert!(
        h.runtime
            .list_workspace_chat_history(&ws.id)
            .await
            .expect("history after closing unpersisted chat")
            .is_empty(),
        "closing an unpersisted empty chat must not leave a Closed row in SQLite"
    );

    // 4. Opening a bound terminal drawer materializes its owning chat first (FK-safe).
    let drawer = store.update(h.visual_cx, |store, cx| {
        store
            .open_or_create_chat_drawer(&chat_drawer.chat_id, cx)
            .expect("open drawer on unpersisted chat")
    });

    h.park();

    h.runtime.flush_db().await;
    let drawer_chat_id = chat_drawer.chat_id.clone();
    let drawer_id = drawer.id.clone();

    let (drawer_chat_row, drawer_term_row) = h
        .runtime
        .db()
        .read(move |db| Ok((db.get_chat(&drawer_chat_id)?, db.get_terminal(&drawer_id)?)))
        .await
        .expect("query drawer chat and terminal");

    assert!(
        drawer_chat_row.is_some(),
        "opening a bound terminal drawer must materialize its chat row first"
    );
    assert!(
        drawer_term_row.is_some(),
        "bound terminal drawer must persist cleanly with foreign key intact"
    );

    // 5. Sending the first prompt materializes the chat preserving pre-start rename & pin.
    store.update(h.visual_cx, |store, cx| {
        store.select_chat(&chat_send.chat_id, cx);
    });
    h.park();
    h.submit_prompt("Persist me now");

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.chats()
                    .iter()
                    .find(|c| c.chat_id == chat_send.chat_id)
                    .is_some_and(|c| c.phase == ChatPhase::Ready)
            })
        })
        .await,
        "first prompt must start session and settle cleanly"
    );

    h.runtime.flush_db().await;
    let send_id = chat_send.chat_id.clone();

    let persisted_send = h
        .runtime
        .db()
        .read(move |db| db.get_chat(&send_id))
        .await
        .expect("read materialized chat")
        .expect("chat must exist in SQLite after first prompt");
    assert_eq!(persisted_send.effective_title(), "Draft Custom Title");
    assert!(persisted_send.pinned);
    assert!(persisted_send.last_activity_at_ms.is_some());

    // 6. Resetting via `/new` keeps the fresh replacement chat unpersisted in SQLite.
    h.submit_prompt("/new");
    h.park();
    let reset_chat_id = store
        .read_with(h.visual_cx, |s, _| s.active_chat_id().cloned())
        .expect("replacement chat after /new");
    assert_ne!(reset_chat_id, chat_send.chat_id);
    h.runtime.flush_db().await;
    let reset_check_id = reset_chat_id.clone();

    let reset_row = h
        .runtime
        .db()
        .read(move |db| db.get_chat(&reset_check_id))
        .await
        .expect("read reset chat");

    assert!(
        reset_row.is_none(),
        "replacement empty chat from /new must stay unpersisted until used"
    );
}
