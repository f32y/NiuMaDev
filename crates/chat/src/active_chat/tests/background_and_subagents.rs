use std::future::{Future, pending};
use std::pin::pin;
use std::sync::atomic::AtomicUsize;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::Duration;

use nmd_protocol::chat::{BackgroundTaskItem, BackgroundTaskStatus, SubagentStatus};
use tokio::sync::Notify;
use tokio::time::sleep;

use super::super::*;
use super::{ActiveChatHarness, bg_task};
use crate::agent_client::{
    BoxFuture, ClientSessionPolicy, LoadedSubagentHistory, PromptOutcome, PromptStopReason,
    PromptSubmission, SubagentDelta, TranscriptEvent,
};
use crate::test_support::TestAgentClient;

struct BackgroundTurnClient {
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    is_daemon: bool,
    task_id: String,
}

impl TestAgentClient for BackgroundTurnClient {
    fn send_prompt(
        &self,
        _external_chat_id: ExternalChatId,
        _submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
        let events_tx = self.events_tx.clone();
        let is_daemon = self.is_daemon;
        let task_id = self.task_id.clone();

        Box::pin(async move {
            let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(bg_task(
                &task_id,
                "cargo test",
                "cargo test",
                BackgroundTaskStatus::Running,
                is_daemon,
            )));

            let _ = events_tx.send(ClientEvent::main_transcript(
                TranscriptEvent::AssistantTextDelta(
                    "Waiting for background task to finish...".to_string(),
                ),
            ));

            Ok(PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            })
        })
    }
}

#[tokio::test]
async fn background_task_keeps_phase_prompting_until_reactive_followup_settles() {
    let (events_tx, events_rx) = mpsc::unbounded_channel();

    let client: SharedAgentClient = Arc::new(BackgroundTurnClient {
        events_tx: events_tx.clone(),
        is_daemon: false,
        task_id: "conv-1/task-42".to_string(),
    });

    let bg_policy = ClientSessionPolicy {
        supports_reactive_background_activity: true,
        awaits_background_work_after_turn: true,
        ..ClientSessionPolicy::default()
    };

    let opened = ActiveChatHarness::new("chat-bg-hold", "ws-bg", ProviderType::Antigravity)
        .with_session_policy(bg_policy)
        .with_client(client, events_rx)
        .open()
        .await;
    let active = opened.active;

    active
        .submit_prompt("Run tests".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit prompt");

    // Allow send_prompt to resolve with EndTurn and drain events.
    sleep(Duration::from_millis(80)).await;

    assert_eq!(
        active.attach(None).await.0.slots.phase,
        ChatPhase::Prompting,
        "phase must stay Prompting while a non-daemon background task is running"
    );

    // Settle the background task and emit a reactive follow-up reply.
    let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(bg_task(
        "conv-1/task-42",
        "cargo test",
        "cargo test",
        BackgroundTaskStatus::Completed,
        false,
    )));

    sleep(Duration::from_millis(30)).await;
    let _ = events_tx.send(ClientEvent::main_transcript(
        TranscriptEvent::AssistantTextDelta("All tests passed!".to_string()),
    ));
    sleep(Duration::from_millis(50)).await;

    assert_eq!(
        active.attach(None).await.0.slots.phase,
        ChatPhase::Prompting,
        "phase must stay Prompting during reactive follow-up streaming"
    );

    // Wait for the reactive idle settle window to finish cleanly.
    let mut settled = false;

    for _ in 0..40 {
        if active.attach(None).await.0.slots.phase == ChatPhase::Ready {
            settled = true;
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }

    assert!(
        settled,
        "phase must return to Ready after reactive follow-up finishes"
    );
    active.close().await;
}

#[tokio::test]
async fn background_wait_cancel_and_daemon_task_return_to_ready() {
    // 1. Clicking Stop while awaiting a background task returns immediately to Ready.
    let (events_tx, events_rx) = mpsc::unbounded_channel();

    let client: SharedAgentClient = Arc::new(BackgroundTurnClient {
        events_tx,
        is_daemon: false,
        task_id: "conv-2/task-stop".to_string(),
    });

    let bg_policy = ClientSessionPolicy {
        supports_reactive_background_activity: true,
        awaits_background_work_after_turn: true,
        ..ClientSessionPolicy::default()
    };

    let opened = ActiveChatHarness::new("chat-bg-cancel", "ws-bg-2", ProviderType::Antigravity)
        .with_session_policy(bg_policy)
        .with_client(client, events_rx)
        .open()
        .await;
    let active = opened.active;

    active
        .submit_prompt("Run long job".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit");
    sleep(Duration::from_millis(80)).await;
    assert_eq!(
        active.attach(None).await.0.slots.phase,
        ChatPhase::Prompting
    );
    active.cancel_turn().await.expect("cancel turn");
    assert_eq!(active.attach(None).await.0.slots.phase, ChatPhase::Ready);
    active.close().await;

    // 2. Long-lived daemons (IsDaemon: true) must not hold the chat in Prompting after EndTurn.
    let (daemon_tx, daemon_rx) = mpsc::unbounded_channel();

    let daemon_client: SharedAgentClient = Arc::new(BackgroundTurnClient {
        events_tx: daemon_tx,
        is_daemon: true,
        task_id: "conv-2/task-daemon".to_string(),
    });

    let daemon_opened =
        ActiveChatHarness::new("chat-bg-daemon", "ws-bg-2", ProviderType::Antigravity)
            .with_session_policy(bg_policy)
            .with_client(daemon_client, daemon_rx)
            .open()
            .await;
    let daemon_active = daemon_opened.active;

    daemon_active
        .submit_prompt("Start dev server".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit daemon");
    sleep(Duration::from_millis(80)).await;

    assert_eq!(
        daemon_active.attach(None).await.0.slots.phase,
        ChatPhase::Ready,
        "daemon background tasks must not keep the composer locked in Prompting"
    );

    daemon_active.close().await;
}

#[tokio::test]
async fn background_poller_and_task_rebind_settle_antigravity_turn_to_ready() {
    struct PollingSubagentClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        poll_count: Arc<AtomicUsize>,
    }

    impl TestAgentClient for PollingSubagentClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let events_tx = self.events_tx.clone();

            Box::pin(async move {
                // Emit a provisional task, rebind to canonical ID, and spawn a subagent.
                let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(bg_task(
                    "tc-prov-1",
                    "Run analysis",
                    "rg foo",
                    BackgroundTaskStatus::Running,
                    false,
                )));

                let _ = events_tx.send(ClientEvent::BackgroundTaskRebound {
                    from_task_id: BackgroundTaskId::from("tc-prov-1"),
                    to_task_id: BackgroundTaskId::from("conv-poll/task-5"),
                });

                let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(bg_task(
                    "conv-poll/task-5",
                    "Run analysis",
                    "rg foo",
                    BackgroundTaskStatus::Running,
                    false,
                )));

                let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                    subagent_id: SubagentId::from("sub-poll-1"),
                    status: Some(SubagentStatus::Running),
                    started_at_ms: Some(now_ms()),
                    ..SubagentDelta::default()
                }));

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }

        fn poll_background_work(&self, _external_chat_id: ExternalChatId) -> BoxFuture<'_, ()> {
            let events_tx = self.events_tx.clone();
            let count = self.poll_count.fetch_add(1, Ordering::AcqRel);

            Box::pin(async move {
                if count == 0 {
                    let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(bg_task(
                        "conv-poll/task-5",
                        "Run analysis",
                        "rg foo",
                        BackgroundTaskStatus::Completed,
                        false,
                    )));

                    let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                        subagent_id: SubagentId::from("sub-poll-1"),
                        status: Some(SubagentStatus::Completed),
                        settled_at_ms: Some(now_ms()),
                        ..SubagentDelta::default()
                    }));
                }
            })
        }
    }

    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let poll_count = Arc::new(AtomicUsize::new(0));
    let client: SharedAgentClient = Arc::new(PollingSubagentClient {
        events_tx,
        poll_count: Arc::clone(&poll_count),
    });

    let bg_policy = ClientSessionPolicy {
        supports_reactive_background_activity: true,
        awaits_background_work_after_turn: true,
        ..ClientSessionPolicy::default()
    };

    let opened = ActiveChatHarness::new("chat-poll-settle", "ws-poll", ProviderType::Antigravity)
        .with_session_policy(bg_policy)
        .with_client(client, events_rx)
        .open()
        .await;
    let active = opened.active;

    active
        .submit_prompt("Analyze files".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit");
    sleep(Duration::from_millis(80)).await;
    let (waiting_snap, _) = active.attach(None).await;
    assert_eq!(waiting_snap.slots.phase, ChatPhase::Prompting);
    assert_eq!(
        waiting_snap.slots.background_tasks.as_ref().map(Vec::len),
        Some(1),
        "rebound task must replace provisional task instead of duplicating"
    );

    let mut settled = false;

    for _ in 0..80 {
        if active.attach(None).await.0.slots.phase == ChatPhase::Ready {
            settled = true;
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }

    assert!(
        poll_count.load(Ordering::Acquire) >= 1,
        "background work poller must poll while waiting_for_background_work is true"
    );
    assert!(
        settled,
        "chat must settle to Ready once poller reconciles background task and subagent"
    );

    // Verify start and settlement entries both exist when intervening items separate them.
    let (final_snap, _) = active.attach(None).await;

    let bg_items: Vec<&BackgroundTaskItem> = final_snap
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::BackgroundTask(bt) => Some(bt.as_ref()),
            _ => None,
        })
        .collect();

    assert_eq!(
        bg_items.len(),
        2,
        "background task settling after intervening subagent item must emit both start and finish entries"
    );
    assert!(!bg_items[0].is_settlement_entry());
    assert!(bg_items[1].is_settlement_entry());
    assert_eq!(bg_items[0].task_id.as_str(), "conv-poll/task-5");
    assert_eq!(bg_items[1].task_id.as_str(), "conv-poll/task-5");
    active.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_subagent_history_load_releases_in_flight_slot_and_non_tokio_submit_uses_stored_handle()
 {
    struct CancellableHistoryClient {
        load_calls: Arc<AtomicUsize>,
        first_call_entered: Arc<Notify>,
        prompts_received: Arc<Mutex<Vec<String>>>,
    }

    impl TestAgentClient for CancellableHistoryClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            self.prompts_received.lock().push(submission.text);

            Box::pin(async {
                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }

        fn load_subagent_history(
            &self,
            _external_chat_id: ExternalChatId,
            _subagent_id: SubagentId,
        ) -> BoxFuture<'_, Result<Option<LoadedSubagentHistory>, ChatError>> {
            let call_idx = self.load_calls.fetch_add(1, Ordering::SeqCst);
            let entered = Arc::clone(&self.first_call_entered);

            Box::pin(async move {
                if call_idx == 0 {
                    entered.notify_one();
                    pending::<()>().await;
                }

                Ok(Some(LoadedSubagentHistory {
                    events: vec![TranscriptEvent::AssistantTextDelta(
                        "recovered history".to_string(),
                    )],
                    summary_patch: None,
                    refresh_on_reopen: false,
                }))
            })
        }
    }

    let load_calls = Arc::new(AtomicUsize::new(0));
    let first_call_entered = Arc::new(Notify::new());
    let prompts_received = Arc::new(Mutex::new(Vec::new()));

    let client: SharedAgentClient = Arc::new(CancellableHistoryClient {
        load_calls: Arc::clone(&load_calls),
        first_call_entered: Arc::clone(&first_call_entered),
        prompts_received: Arc::clone(&prompts_received),
    });

    let (events_tx, events_rx) = mpsc::unbounded_channel();

    let opened = ActiveChatHarness::new("chat-guards", "ws-guards", ProviderType::Claude)
        .without_seed()
        .with_provider_id("claude")
        .with_client(client, events_rx)
        .with_coalesce_ms(0)
        .open()
        .await;
    let active = opened.active;

    let sub_id = SubagentId::from("sub-cancel-test");
    let mut delta = SubagentDelta::new(sub_id.clone());
    delta.label = Some("Worker".to_string());
    delta.status = Some(SubagentStatus::Completed);
    delta.has_transcript = Some(true);
    let _ = events_tx.send(ClientEvent::SubagentUpserted(delta));
    active.drain_pending_events().await;

    // 1. Start and cancel the first history load mid-await.
    let active_first = Arc::clone(&active);
    let sub_first = sub_id.clone();

    let task = tokio::spawn(async move {
        let _ = active_first
            .load_subagent_history_if_needed(sub_first)
            .await;
    });

    first_call_entered.notified().await;
    task.abort();
    let _ = task.await;

    // 2. Subsequent load must NOT be permanently blocked by the cancelled load.
    let snap = active
        .load_subagent_history_if_needed(sub_id)
        .await
        .expect("second load must succeed after first was cancelled");
    assert_eq!(load_calls.load(Ordering::SeqCst), 2);
    assert!(!snap.view.items.is_empty());

    // 3. Submitting a prompt from a non-Tokio OS thread uses stored tokio_handle cleanly.
    struct ThreadWaker(Thread);

    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    fn block_on_off_thread<F: Future>(future: F) -> F::Output {
        let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
        let mut cx = Context::from_waker(&waker);
        let mut fut = pin!(future);

        loop {
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(output) => return output,
                Poll::Pending => thread::park(),
            }
        }
    }

    let active_off_thread = Arc::clone(&active);

    let submit_result = thread::spawn(move || {
        assert!(TokioHandle::try_current().is_err());
        block_on_off_thread(active_off_thread.submit_prompt(
            "from ui thread".to_string(),
            Vec::new(),
            Vec::new(),
        ))
    })
    .join()
    .expect("non-tokio thread must not panic");
    assert!(submit_result.is_ok());

    for _ in 0..50 {
        if !prompts_received.lock().is_empty() && active.phase() == ChatPhase::Ready {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(
        prompts_received.lock().as_slice(),
        &["from ui thread".to_string()]
    );
}

#[tokio::test]
async fn stop_subagent_not_running_settles_stale_active_and_preserves_backend_terminal_status() {
    use nmd_protocol::chat::SubagentStopOutcome;

    struct NotRunningStopClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
    }

    impl TestAgentClient for NotRunningStopClient {
        fn stop_subagent(
            &self,
            _external_chat_id: ExternalChatId,
            subagent_id: SubagentId,
        ) -> BoxFuture<'_, Result<SubagentStopOutcome, ChatError>> {
            let events_tx = self.events_tx.clone();

            Box::pin(async move {
                if subagent_id.as_str() == "sub-already-done" {
                    let _ = events_tx.send(ClientEvent::SubagentUpserted(
                        SubagentDelta::new(subagent_id).settle(SubagentStatus::Completed, now_ms()),
                    ));
                }

                Ok(SubagentStopOutcome::NotRunning)
            })
        }
    }

    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let client: SharedAgentClient = Arc::new(NotRunningStopClient {
        events_tx: events_tx.clone(),
    });

    let opened = ActiveChatHarness::new("chat-stop-nr", "ws-stop-nr", ProviderType::Codex)
        .without_seed()
        .with_provider_id("codex")
        .with_client(client, events_rx)
        .with_coalesce_ms(0)
        .open()
        .await;
    let active = opened.active;

    for id in ["sub-stale", "sub-already-done"] {
        let _ = events_tx.send(ClientEvent::SubagentUpserted(
            SubagentDelta::new(SubagentId::from(id))
                .with_label(Some(id.to_string()))
                .with_status(SubagentStatus::Running)
                .with_can_stop(true),
        ));
    }

    active.drain_pending_events().await;

    // 1. Stale active subagent with NotRunning outcome settles to Stopped instead of staying Running.
    let stale_outcome = active
        .stop_subagent(SubagentId::from("sub-stale"))
        .await
        .expect("stop stale subagent");
    assert_eq!(stale_outcome, SubagentStopOutcome::NotRunning);

    // 2. Backend-reconciled Completed event emitted before NotRunning is preserved.
    let done_outcome = active
        .stop_subagent(SubagentId::from("sub-already-done"))
        .await
        .expect("stop already-done subagent");
    assert_eq!(done_outcome, SubagentStopOutcome::NotRunning);

    let (snap, _) = active.attach(None).await;
    let subagents = snap.slots.subagents.as_deref().unwrap_or_default();

    let stale = subagents
        .iter()
        .find(|s| s.subagent_id.as_str() == "sub-stale")
        .expect("sub-stale summary");
    assert_eq!(stale.status, SubagentStatus::Stopped);
    assert!(!stale.can_stop);

    let done = subagents
        .iter()
        .find(|s| s.subagent_id.as_str() == "sub-already-done")
        .expect("sub-already-done summary");
    assert_eq!(done.status, SubagentStatus::Completed);
    assert!(!done.can_stop);

    active.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn evicted_subagent_reopen_aborts_on_flush_failure_and_recovers_without_data_loss() {
    use crate::agent_client::TranscriptTarget;
    use crate::subagent_coordinator::MAX_HOT_SUBAGENT_STREAMS;

    struct IdleTestClient;

    impl TestAgentClient for IdleTestClient {}

    let (events_tx, events_rx) = mpsc::unbounded_channel();

    let opened = ActiveChatHarness::new(
        "chat-sub-rehydrate-fail",
        "ws-sub-fail",
        ProviderType::Codex,
    )
    .with_client(Arc::new(IdleTestClient), events_rx)
    .with_coalesce_ms(0)
    .open()
    .await;
    let active = opened.active;
    let db = opened.db;

    let victim_id = SubagentId::from("sub-victim-0");

    let _ = events_tx.send(ClientEvent::SubagentUpserted(
        SubagentDelta::new(victim_id.clone())
            .with_label(Some("Victim".to_string()))
            .with_status(SubagentStatus::Running)
            .with_started_at(Some(1_000)),
    ));

    let _ = events_tx.send(ClientEvent::Transcript {
        target: TranscriptTarget::Subagent {
            subagent_id: victim_id.clone(),
            parent_subagent_id: None,
        },
        event: TranscriptEvent::AssistantTextDelta("saved-text".to_string()),
    });

    active.drain_pending_events().await;
    active.checkpoint_to_storage().await;

    // Block subsequent SQLite writes to `subagent_transcript_items` so the newer delta cannot
    // persist when `sub-victim-0` is LRU-evicted.
    db.write(|db| {
        db.execute_batch_for_test(
            "CREATE TRIGGER fail_sub_ins BEFORE INSERT ON subagent_transcript_items BEGIN SELECT RAISE(ABORT, 'sim'); END;\
             CREATE TRIGGER fail_sub_upd BEFORE UPDATE ON subagent_transcript_items BEGIN SELECT RAISE(ABORT, 'sim'); END;",
        )
    })
    .await
    .expect("install failure triggers");

    let _ = events_tx.send(ClientEvent::Transcript {
        target: TranscriptTarget::Subagent {
            subagent_id: victim_id.clone(),
            parent_subagent_id: None,
        },
        event: TranscriptEvent::AssistantTextDelta("body-0".to_string()),
    });

    let _ = events_tx.send(ClientEvent::SubagentUpserted(
        SubagentDelta::new(victim_id.clone())
            .with_status(SubagentStatus::Completed)
            .with_settled_at(Some(2_000)),
    ));

    // Create enough newer terminal subagents to evict `sub-victim-0` from the hot LRU cache.
    for idx in 1..=MAX_HOT_SUBAGENT_STREAMS {
        let id = SubagentId::from(format!("sub-fill-{idx}"));

        let _ = events_tx.send(ClientEvent::SubagentUpserted(
            SubagentDelta::new(id.clone())
                .with_label(Some(format!("Fill {idx}")))
                .with_status(SubagentStatus::Running)
                .with_started_at(Some(2_000 + idx as u64)),
        ));

        let _ = events_tx.send(ClientEvent::Transcript {
            target: TranscriptTarget::Subagent {
                subagent_id: id.clone(),
                parent_subagent_id: None,
            },
            event: TranscriptEvent::AssistantTextDelta(format!("fill-{idx}")),
        });

        let _ = events_tx.send(ClientEvent::SubagentUpserted(
            SubagentDelta::new(id)
                .with_status(SubagentStatus::Completed)
                .with_settled_at(Some(3_000 + idx as u64)),
        ));
    }

    active.drain_pending_events().await;
    sleep(Duration::from_millis(80)).await;

    // While SQLite writes still fail, reopening the evicted subagent must abort instead of
    // loading stale `"saved-text"` and wiping the queued `"saved-textbody-0"` retry persist.
    assert!(
        active.open_subagent(&victim_id, Some(50)).await.is_none(),
        "reopen must abort when flushing pending evicted persist fails"
    );

    // Once SQLite recovers, reopening must flush the preserved pending persist and return the
    // full `"saved-textbody-0"` text with zero data loss.
    db.write(|db| {
        db.execute_batch_for_test("DROP TRIGGER fail_sub_ins; DROP TRIGGER fail_sub_upd;")
    })
    .await
    .expect("drop failure triggers");

    let (view, _handle, _needs_history) = active
        .open_subagent(&victim_id, Some(50))
        .await
        .expect("reopen should succeed once SQLite recovers");

    let assistant_texts: Vec<&str> = view
        .view
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) => Some(msg.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(assistant_texts, vec!["saved-textbody-0"]);

    active.close().await;
}
