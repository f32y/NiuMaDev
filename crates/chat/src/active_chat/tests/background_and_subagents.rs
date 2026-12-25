use std::time::Duration;

use nmd_protocol::chat::{BackgroundTaskItem, BackgroundTaskType};
use tempfile::TempDir;
use tokio::time::sleep;

use super::super::*;
use super::{test_chat_record, test_workspace};
use crate::agent_client::{BoxFuture, SubagentDelta, TranscriptEvent};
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
            let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(BackgroundTask {
                task_id: BackgroundTaskId::from(task_id),
                group_id: "default".to_string(),
                turn: 1,
                task_type: BackgroundTaskType::Command,
                label: "cargo test".to_string(),
                command: Some("cargo test".to_string()),
                status: BackgroundTaskStatus::Running,
                started_at_ms: now_ms(),
                can_stop: Some(false),
                has_output: Some(false),
                is_daemon: Some(is_daemon),
                ..BackgroundTask::default()
            }));

            let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                delta: "Waiting for background task to finish...".to_string(),
            });

            Ok(PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            })
        })
    }
}

#[tokio::test]
async fn background_task_keeps_phase_prompting_until_reactive_followup_settles() {
    let dir = TempDir::new().expect("temp dir");
    let db = Database::open_in_memory().expect("db");
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
    let (events_tx, events_rx) = mpsc::unbounded_channel();

    let client: SharedAgentClient = Arc::new(BackgroundTurnClient {
        events_tx: events_tx.clone(),
        is_daemon: false,
        task_id: "conv-1/task-42".to_string(),
    });

    let workspace = test_workspace("ws-bg", "Bg", dir.path().to_string_lossy().to_string());

    let record = test_chat_record(
        "chat-bg-hold",
        workspace.id.as_str(),
        ProviderType::Antigravity,
        "ext-bg",
        workspace.root_path.clone(),
        "Bg Hold",
    );
    let rec_seed = record.clone();

    db.write(move |db| {
        db.upsert_workspace(&workspace, None)?;
        db.upsert_chat(&rec_seed)
    })
    .await
    .expect("seed");

    let active = ActiveChat::open(ActiveChatInit {
        record,
        initial_items: Vec::new(),
        initial_slots: ViewSlots {
            phase: ChatPhase::Ready,
            ..ViewSlots::default()
        },
        capabilities: ClientCapabilities::default(),
        client: Some(client),
        events_rx: Some(events_rx),
        publisher_config: ViewPublisherConfig::default(),
        db,
        blobs,
        thought_level_memory: None,
        mcp_approvals: None,
        auto_allow_mcp_in_auto_mode: false,
        prompt_injector: None,
    })
    .await;

    active
        .submit_prompt("Run tests".to_string(), Vec::new(), Vec::new())
        .expect("submit prompt");

    // Allow send_prompt to resolve with EndTurn and drain events.
    sleep(Duration::from_millis(80)).await;
    let (snap_waiting, _) = active.attach(None);

    assert_eq!(
        snap_waiting.slots.phase,
        ChatPhase::Prompting,
        "phase must stay Prompting while a non-daemon background task is running"
    );

    // Settle the background task and emit a reactive follow-up reply.
    let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(BackgroundTask {
        task_id: BackgroundTaskId::from("conv-1/task-42"),
        group_id: "default".to_string(),
        turn: 1,
        task_type: BackgroundTaskType::Command,
        label: "cargo test".to_string(),
        command: Some("cargo test".to_string()),
        cwd: None,
        status: BackgroundTaskStatus::Completed,
        started_at_ms: now_ms(),
        settled_at_ms: Some(now_ms()),
        duration_ms: Some(100),
        exit_code: Some(0),
        progress: None,
        summary: None,
        error: None,
        output_preview: None,
        output_file: None,
        resource_links: None,
        parent_tool_call_id: None,
        parent_subagent_id: None,
        can_stop: Some(false),
        has_output: Some(false),
        is_daemon: Some(false),
    }));

    sleep(Duration::from_millis(30)).await;
    let _ = events_tx.send(ClientEvent::AssistantTextDelta {
        delta: "All tests passed!".to_string(),
    });
    sleep(Duration::from_millis(50)).await;
    let (snap_streaming, _) = active.attach(None);

    assert_eq!(
        snap_streaming.slots.phase,
        ChatPhase::Prompting,
        "phase must stay Prompting during reactive follow-up streaming"
    );

    // Wait for the reactive idle settle window to finish cleanly.
    let mut settled = false;

    for _ in 0..40 {
        let (snap, _) = active.attach(None);
        if snap.slots.phase == ChatPhase::Ready {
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
    let dir = TempDir::new().expect("temp dir");
    let db = Database::open_in_memory().expect("db");
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));

    let workspace = test_workspace("ws-bg-2", "Bg2", dir.path().to_string_lossy().to_string());
    let ws_seed = workspace.clone();
    db.write(move |db| db.upsert_workspace(&ws_seed, None))
        .await
        .expect("ws");

    // 1. Clicking Stop while awaiting a background task returns immediately to Ready.
    let (events_tx, events_rx) = mpsc::unbounded_channel();

    let client: SharedAgentClient = Arc::new(BackgroundTurnClient {
        events_tx,
        is_daemon: false,
        task_id: "conv-2/task-stop".to_string(),
    });

    let record = test_chat_record(
        "chat-bg-cancel",
        workspace.id.as_str(),
        ProviderType::Antigravity,
        "ext-bg-cancel",
        workspace.root_path.clone(),
        "Bg Cancel",
    );
    let rec_seed = record.clone();
    db.write(move |db| db.upsert_chat(&rec_seed))
        .await
        .expect("chat");

    let active = ActiveChat::open(ActiveChatInit {
        record,
        initial_items: Vec::new(),
        initial_slots: ViewSlots {
            phase: ChatPhase::Ready,
            ..ViewSlots::default()
        },
        capabilities: ClientCapabilities::default(),
        client: Some(client),
        events_rx: Some(events_rx),
        publisher_config: ViewPublisherConfig::default(),
        db: db.clone(),
        blobs: Arc::clone(&blobs),
        thought_level_memory: None,
        mcp_approvals: None,
        auto_allow_mcp_in_auto_mode: false,
        prompt_injector: None,
    })
    .await;

    active
        .submit_prompt("Run long job".to_string(), Vec::new(), Vec::new())
        .expect("submit");
    sleep(Duration::from_millis(80)).await;
    assert_eq!(active.attach(None).0.slots.phase, ChatPhase::Prompting);
    active.cancel_turn().await.expect("cancel turn");
    assert_eq!(active.attach(None).0.slots.phase, ChatPhase::Ready);
    active.close().await;

    // Long-lived daemons (IsDaemon: true) must not hold the chat in Prompting after EndTurn.
    let (daemon_tx, daemon_rx) = mpsc::unbounded_channel();

    let daemon_client: SharedAgentClient = Arc::new(BackgroundTurnClient {
        events_tx: daemon_tx,
        is_daemon: true,
        task_id: "conv-2/task-daemon".to_string(),
    });

    let daemon_record = test_chat_record(
        "chat-bg-daemon",
        workspace.id.as_str(),
        ProviderType::Antigravity,
        "ext-bg-daemon",
        workspace.root_path.clone(),
        "Bg Daemon",
    );
    let daemon_seed = daemon_record.clone();
    db.write(move |db| db.upsert_chat(&daemon_seed))
        .await
        .expect("daemon chat");

    let daemon_active = ActiveChat::open(ActiveChatInit {
        record: daemon_record,
        initial_items: Vec::new(),
        initial_slots: ViewSlots {
            phase: ChatPhase::Ready,
            ..ViewSlots::default()
        },
        capabilities: ClientCapabilities::default(),
        client: Some(daemon_client),
        events_rx: Some(daemon_rx),
        publisher_config: ViewPublisherConfig::default(),
        db,
        blobs,
        thought_level_memory: None,
        mcp_approvals: None,
        auto_allow_mcp_in_auto_mode: false,
        prompt_injector: None,
    })
    .await;

    daemon_active
        .submit_prompt("Start dev server".to_string(), Vec::new(), Vec::new())
        .expect("submit daemon");
    sleep(Duration::from_millis(80)).await;

    assert_eq!(
        daemon_active.attach(None).0.slots.phase,
        ChatPhase::Ready,
        "daemon background tasks must not keep the composer locked in Prompting"
    );

    daemon_active.close().await;
}

#[tokio::test]
async fn background_poller_and_task_rebind_settle_antigravity_turn_to_ready() {
    use std::sync::atomic::AtomicUsize;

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
                // Emit a provisional background task, rebind it to its canonical ID, and also
                // spawn a running subagent before EndTurn.
                let make_task = |id: &str| BackgroundTask {
                    task_id: BackgroundTaskId::from(id),
                    group_id: "default".to_string(),
                    turn: 1,
                    task_type: BackgroundTaskType::Command,
                    label: "Run analysis".to_string(),
                    command: Some("rg foo".to_string()),
                    status: BackgroundTaskStatus::Running,
                    started_at_ms: now_ms(),
                    can_stop: Some(false),
                    has_output: Some(false),
                    is_daemon: Some(false),
                    ..BackgroundTask::default()
                };

                let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(make_task("tc-prov-1")));
                let _ = events_tx.send(ClientEvent::BackgroundTaskRebound {
                    from_task_id: BackgroundTaskId::from("tc-prov-1"),
                    to_task_id: BackgroundTaskId::from("conv-poll/task-5"),
                });
                let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(make_task(
                    "conv-poll/task-5",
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
                    let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(BackgroundTask {
                        task_id: BackgroundTaskId::from("conv-poll/task-5"),
                        group_id: "default".to_string(),
                        turn: 1,
                        task_type: BackgroundTaskType::Command,
                        label: "Run analysis".to_string(),
                        command: Some("rg foo".to_string()),
                        status: BackgroundTaskStatus::Completed,
                        started_at_ms: now_ms(),
                        settled_at_ms: Some(now_ms()),
                        duration_ms: Some(100),
                        exit_code: Some(0),
                        can_stop: Some(false),
                        has_output: Some(false),
                        is_daemon: Some(false),
                        ..BackgroundTask::default()
                    }));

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

    let dir = TempDir::new().expect("temp dir");
    let db = Database::open_in_memory().expect("db");
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let poll_count = Arc::new(AtomicUsize::new(0));
    let client: SharedAgentClient = Arc::new(PollingSubagentClient {
        events_tx,
        poll_count: Arc::clone(&poll_count),
    });
    let workspace = test_workspace("ws-poll", "Poll", dir.path().to_string_lossy().to_string());

    let record = test_chat_record(
        "chat-poll-settle",
        workspace.id.as_str(),
        ProviderType::Antigravity,
        "ext-poll",
        workspace.root_path.clone(),
        "Poll Settle",
    );
    let rec_seed = record.clone();

    db.write(move |db| {
        db.upsert_workspace(&workspace, None)?;
        db.upsert_chat(&rec_seed)
    })
    .await
    .expect("seed");

    let active = ActiveChat::open(ActiveChatInit {
        record,
        initial_items: Vec::new(),
        initial_slots: ViewSlots {
            phase: ChatPhase::Ready,
            ..ViewSlots::default()
        },
        capabilities: ClientCapabilities::default(),
        client: Some(client),
        events_rx: Some(events_rx),
        publisher_config: ViewPublisherConfig::default(),
        db,
        blobs,
        thought_level_memory: None,
        mcp_approvals: None,
        auto_allow_mcp_in_auto_mode: false,
        prompt_injector: None,
    })
    .await;

    active
        .submit_prompt("Analyze files".to_string(), Vec::new(), Vec::new())
        .expect("submit");
    sleep(Duration::from_millis(80)).await;
    let (waiting_snap, _) = active.attach(None);
    assert_eq!(waiting_snap.slots.phase, ChatPhase::Prompting);
    assert_eq!(
        waiting_snap.slots.background_tasks.as_ref().map(Vec::len),
        Some(1),
        "rebound task must replace provisional task instead of duplicating"
    );

    let mut settled = false;

    for _ in 0..80 {
        if active.attach(None).0.slots.phase == ChatPhase::Ready {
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
    let (final_snap, _) = active.attach(None);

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
    use std::future::pending;
    use std::sync::atomic::AtomicUsize;
    use std::thread;

    use nmd_protocol::chat::ChatBackendMeta;
    use nmd_protocol::workspace::{ChatLifecycle, ChatType};
    use tokio::sync::Notify;

    use crate::agent_client::LoadedSubagentHistory;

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

    let dir = TempDir::new().expect("temp dir");

    let db = Database::open_in_memory().expect("in-memory sqlite");

    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blob store"));

    let record = ChatRecord {
        chat_id: ChatId::from("chat-phase0-guards"),
        workspace_id: WorkspaceId::from("ws-phase0"),
        provider_id: Some(ProviderId::from("claude")),
        provider_type: ProviderType::Claude,
        external_chat_id: ExternalChatId::from("ext-guard"),
        cwd: dir.path().to_string_lossy().to_string(),
        title: "Phase 0 Guards".to_string(),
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
        plan: Vec::new(),
        usage: None,
        backend_meta: ChatBackendMeta::default(),
        created_at_ms: 1,
        updated_at_ms: 1,
        last_activity_at_ms: None,
        archived_at_ms: None,
    };

    let load_calls = Arc::new(AtomicUsize::new(0));
    let first_call_entered = Arc::new(Notify::new());
    let prompts_received = Arc::new(Mutex::new(Vec::new()));

    let client: SharedAgentClient = Arc::new(CancellableHistoryClient {
        load_calls: Arc::clone(&load_calls),
        first_call_entered: Arc::clone(&first_call_entered),
        prompts_received: Arc::clone(&prompts_received),
    });

    let (events_tx, events_rx) = mpsc::unbounded_channel();

    let active = ActiveChat::open(ActiveChatInit {
        record,
        initial_items: Vec::new(),
        initial_slots: ViewSlots {
            phase: ChatPhase::Ready,
            ..ViewSlots::default()
        },
        capabilities: ClientCapabilities::default(),
        client: Some(client),
        events_rx: Some(events_rx),
        publisher_config: ViewPublisherConfig {
            coalesce_ms: 0,
            ..ViewPublisherConfig::default()
        },
        db,
        blobs,
        thought_level_memory: None,
        mcp_approvals: None,
        auto_allow_mcp_in_auto_mode: false,
        prompt_injector: None,
    })
    .await;

    // Register a subagent via event so apply_loaded_history has a target entry.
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

    // 3. Submitting a prompt from a non-Tokio OS thread must use stored tokio_handle without panicking.
    let active_off_thread = Arc::clone(&active);

    let submit_result = thread::spawn(move || {
        active_off_thread.submit_prompt("from ui thread".to_string(), Vec::new(), Vec::new())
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
