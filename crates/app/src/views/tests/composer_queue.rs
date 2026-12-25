use std::fs;
use std::sync::Arc;
use std::time::Duration;

use gpui::{Modifiers, MouseButton, TestAppContext};
use gpui_tokio::Tokio;
use nmd_base::id::{ExternalChatId, ProviderId};
use nmd_chat::agent_client::{
    BoxFuture, ChatSessionStart, ClientCapabilities, ClientEvent, InitializeOutcome, PromptOutcome,
    PromptStopReason, PromptSubmission,
};
use nmd_chat::error::ChatError;
use nmd_chat::test_support::{TestAgentClient, simple_client_factory};
use nmd_protocol::chat::{
    ChatConfigOption, ChatPhase, ChatSnapshot, ConfigSelectOption, QueuedPromptItem, ViewCursor,
    ViewSlots,
};
use nmd_protocol::provider::{
    DiscoveredProviderModel, ModelOptionChoice, ModelOptionDescriptor, ProviderType,
};
use nmd_storage::mcp::McpServerConfig;
use nmd_storage::preferences::{AppPreferencesPatch, BusySubmitBehavior};
use nmd_storage::provider::PromptCacheTtl;
use nmd_ui::OverlayMotion;
use parking_lot::Mutex;
use tempfile::TempDir;
use tokio::sync::{mpsc, oneshot};

use super::super::test_support::{
    click_debug, click_debug_no_park, init_test_app, mount_main_view, mount_main_view_raw,
    wait_for_runtime, wait_until,
};
use crate::app_runtime::{AppRuntime, now_ms};
use crate::views::composer_view::{ComposerEvent, ComposerSessionState, is_queued_item_expandable};

struct RecordingPrestartClient {
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    call_log: Arc<Mutex<Vec<String>>>,
    turn_release: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
    options: Arc<Mutex<Vec<ChatConfigOption>>>,
}

impl TestAgentClient for RecordingPrestartClient {
    fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>> {
        Box::pin(async {
            Ok(InitializeOutcome {
                agent_name: Some("Mock Claude".to_string()),
                agent_version: None,
                capabilities: ClientCapabilities {
                    supports_images: true,
                    ..ClientCapabilities::default()
                },
            })
        })
    }

    fn start_chat(
        &self,
        _cwd: String,
        _additional_dirs: Vec<String>,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        let initial_options = self.options.lock().clone();

        Box::pin(async move {
            Ok(ChatSessionStart {
                external_chat_id: ExternalChatId::from("ext-prestart-1"),
                config_options: initial_options,
                commands: Vec::new(),
            })
        })
    }

    fn load_chat(
        &self,
        _external_chat_id: ExternalChatId,
        _cwd: String,
        _additional_dirs: Vec<String>,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        Box::pin(async { Err(ChatError::unsupported("load not supported")) })
    }

    fn resume_chat(
        &self,
        _external_chat_id: ExternalChatId,
        _cwd: String,
        _additional_dirs: Vec<String>,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        Box::pin(async { Err(ChatError::unsupported("resume not supported")) })
    }

    fn fork_chat(
        &self,
        _source_external_chat_id: ExternalChatId,
        _cwd: String,
        _additional_dirs: Vec<String>,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        Box::pin(async { Err(ChatError::unsupported("fork not supported")) })
    }

    fn send_prompt(
        &self,
        _external_chat_id: ExternalChatId,
        submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
        let call_log = Arc::clone(&self.call_log);
        let tx = self.events_tx.clone();
        let release_rx = self.turn_release.lock().take();

        Box::pin(async move {
            call_log
                .lock()
                .push(format!("send_prompt:{}", submission.text));
            let _ = tx.send(ClientEvent::AssistantTextDelta {
                delta: "Working on request...".to_string(),
            });

            if let Some(rx) = release_rx {
                let _ = rx.await;
            }

            Ok(PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            })
        })
    }

    fn set_mode(
        &self,
        _external_chat_id: ExternalChatId,
        mode_id: String,
    ) -> BoxFuture<'_, Result<(), ChatError>> {
        let call_log = Arc::clone(&self.call_log);
        let options = Arc::clone(&self.options);
        let tx = self.events_tx.clone();

        Box::pin(async move {
            call_log.lock().push(format!("set_mode:{mode_id}"));

            for opt in options.lock().iter_mut() {
                if opt.id == "mode" {
                    opt.current_value = mode_id.clone();
                }
            }

            let _ = tx.send(ClientEvent::ModeChanged { mode_id });

            Ok(())
        })
    }

    fn set_config_option(
        &self,
        _external_chat_id: ExternalChatId,
        config_id: String,
        value: String,
    ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, ChatError>> {
        let call_log = Arc::clone(&self.call_log);
        let options = Arc::clone(&self.options);

        Box::pin(async move {
            call_log
                .lock()
                .push(format!("set_config:{config_id}={value}"));
            let mut guard = options.lock();

            for opt in guard.iter_mut() {
                if opt.id == config_id {
                    opt.current_value = value.clone();
                }
            }

            Ok(guard.clone())
        })
    }
}

#[gpui::test]
async fn new_chat_shows_prestart_selectors_queues_options_and_locks_mode_while_working(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = temp_dir.path().join("prestart-repo");
    fs::create_dir_all(&workspace_dir).expect("create workspace dir");
    let call_log = Arc::new(Mutex::new(Vec::new()));
    let (release_tx, release_rx) = oneshot::channel::<()>();

    let live_initial_options = vec![
        ChatConfigOption::select(
            "mode",
            "Mode",
            "auto",
            vec![
                ConfigSelectOption::new("auto", "Auto"),
                ConfigSelectOption::new("plan", "Plan"),
            ],
        ),
        ChatConfigOption::select(
            "model",
            "Model",
            "claude-sonnet-4",
            vec![
                ConfigSelectOption::new("claude-sonnet-4", "Claude Sonnet 4"),
                ConfigSelectOption::new("claude-opus-4", "Claude Opus 4"),
            ],
        ),
        ChatConfigOption::select(
            "thought_level",
            "Effort",
            "high",
            vec![
                ConfigSelectOption::new("high", "High"),
                ConfigSelectOption::new("max", "Max"),
            ],
        ),
    ];

    let call_log_for_factory = Arc::clone(&call_log);
    let turn_release_for_factory = Arc::new(Mutex::new(Some(release_rx)));

    let factory = simple_client_factory(move |events_tx| RecordingPrestartClient {
        events_tx,
        call_log: Arc::clone(&call_log_for_factory),
        turn_release: Arc::clone(&turn_release_for_factory),
        options: Arc::new(Mutex::new(live_initial_options.clone())),
    });
    let bridge = AppRuntime::open_in_memory_with_factory(temp_dir.path(), Some(factory))
        .expect("open bridge with recording factory");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;

    let (store, composer) = view.read_with(visual_cx, |main_view, cx| {
        (
            main_view.state().clone(),
            main_view.workspace_view().read(cx).composer_view().clone(),
        )
    });

    let ws_id = store.update(visual_cx, |s, cx| {
        s.set_provider_discovered_models(
            ProviderId::from("claude"),
            vec![
                DiscoveredProviderModel {
                    slug: "claude-sonnet-4".to_string(),
                    name: "Claude Sonnet 4".to_string(),
                    description: None,
                    is_default: Some(true),
                    options: Some(vec![ModelOptionDescriptor::Select {
                        id: "thought_level".to_string(),
                        label: "Effort".to_string(),
                        description: None,
                        choices: vec![
                            ModelOptionChoice {
                                value: "low".to_string(),
                                label: "Low".to_string(),
                                description: None,
                                is_default: None,
                            },
                            ModelOptionChoice {
                                value: "high".to_string(),
                                label: "High".to_string(),
                                description: None,
                                is_default: Some(true),
                            },
                        ],
                    }]),
                },
                DiscoveredProviderModel {
                    slug: "claude-opus-4".to_string(),
                    name: "Claude Opus 4".to_string(),
                    description: None,
                    is_default: None,
                    options: Some(vec![ModelOptionDescriptor::Select {
                        id: "thought_level".to_string(),
                        label: "Effort".to_string(),
                        description: None,
                        choices: vec![
                            ModelOptionChoice {
                                value: "high".to_string(),
                                label: "High".to_string(),
                                description: None,
                                is_default: Some(true),
                            },
                            ModelOptionChoice {
                                value: "max".to_string(),
                                label: "Max".to_string(),
                                description: None,
                                is_default: None,
                            },
                        ],
                    }]),
                },
            ],
            cx,
        );

        let ws = s
            .add_workspace(workspace_dir.to_string_lossy().into_owned(), None, cx)
            .expect("add workspace");

        ws.id
    });

    let chat_id = store
        .update(visual_cx, |s, cx| {
            s.create_chat(Some(ws_id), Some(ProviderId::from("claude")), None, cx)
                .expect("create new chat")
        })
        .chat_id;

    visual_cx.run_until_parked();

    // Before the provider launches, both Mode (with Full access) and Model selectors render immediately.
    assert!(!bridge.is_chat_live(&chat_id));
    let mode_bounds = visual_cx
        .debug_bounds("composer-cfg-mode")
        .expect("permission mode selector must render immediately on new chat");
    let model_bounds = visual_cx
        .debug_bounds("composer-model-select")
        .expect("model selector must render immediately on new chat");
    assert!(mode_bounds.origin.x < model_bounds.origin.x);

    let has_full_access = composer.read_with(visual_cx, |c, _| {
        c.session_config_options()
            .iter()
            .find(|opt| opt.id == "mode")
            .is_some_and(|opt| {
                opt.options
                    .iter()
                    .any(|choice| choice.value == "full-access")
            })
    });

    assert!(
        has_full_access,
        "Full access must be available by default in the permission selector"
    );

    // Pre-start Mode, Model, and Effort selections update composer state without launching the provider.
    composer.update(visual_cx, |_composer, cx| {
        cx.emit(ComposerEvent::SetMode("plan".to_string()));
        cx.emit(ComposerEvent::SetConfigOption {
            config_id: "model".to_string(),
            value: "claude-opus-4".to_string(),
        });
        cx.emit(ComposerEvent::SetConfigOption {
            config_id: "thought_level".to_string(),
            value: "max".to_string(),
        });
    });

    visual_cx.run_until_parked();
    assert!(
        call_log.lock().is_empty(),
        "provider must not be started just from queuing pre-start options"
    );

    let queued_snapshot: Vec<(String, String)> = composer.read_with(visual_cx, |c, _| {
        c.session_config_options()
            .iter()
            .map(|opt| (opt.id.clone(), opt.current_value.clone()))
            .collect()
    });
    assert!(queued_snapshot.contains(&("mode".to_string(), "plan".to_string())));
    assert!(queued_snapshot.contains(&("model".to_string(), "claude-opus-4".to_string())));
    assert!(queued_snapshot.contains(&("thought_level".to_string(), "max".to_string())));

    // First prompt starts the provider, flushes queued options in order, then sends the prompt.
    composer.update(visual_cx, |_composer, cx| {
        cx.emit(ComposerEvent::SubmitPrompt {
            text: "hello".to_string(),
            attachments: Vec::new(),
            references: Vec::new(),
            steer: false,
        });
    });

    wait_until(visual_cx, 80, 10, |_visual_cx| {
        call_log
            .lock()
            .iter()
            .any(|entry| entry == "send_prompt:hello")
    })
    .await;

    assert_eq!(
        *call_log.lock(),
        vec![
            "set_mode:plan".to_string(),
            "set_config:model=claude-opus-4".to_string(),
            "set_config:thought_level=max".to_string(),
            "send_prompt:hello".to_string(),
        ],
        "queued options must flush in mode -> model -> thought_level order before first prompt"
    );

    // While a turn is active, Mode dropdown clicks and runtime set_mode calls are blocked.
    for _ in 0..40 {
        visual_cx.run_until_parked();
        let phase = store.read_with(visual_cx, |s, _| s.active_chat().map(|chat| chat.phase));

        if phase == Some(ChatPhase::Prompting) {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;
    }

    let working_mode_bounds = visual_cx
        .debug_bounds("composer-cfg-mode")
        .expect("mode selector remains visible while disabled");

    visual_cx.simulate_mouse_down(
        working_mode_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_up(
        working_mode_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();
    assert!(
        !composer.read_with(visual_cx, |c, _| c.is_mode_dropdown_open_for_test()),
        "permission mode dropdown must stay closed while agent is working"
    );
    let live_runtime = bridge.chat_runtime().expect("live runtime");

    let busy_set_mode_result = visual_cx
        .update(|_window, cx| {
            let rt = live_runtime.clone();
            let id = chat_id.clone();
            Tokio::spawn(
                cx,
                async move { rt.set_mode(&id, "auto".to_string()).await },
            )
        })
        .await
        .expect("tokio join");

    assert!(
        busy_set_mode_result.is_err(),
        "runtime set_mode must reject mode changes while the agent is working"
    );

    // Releasing the turn restores Ready state and unlocks the Mode selector again.
    let _ = release_tx.send(());

    for _ in 0..80 {
        visual_cx.run_until_parked();
        let phase = store.read_with(visual_cx, |s, _| s.active_chat().map(|chat| chat.phase));

        if phase == Some(ChatPhase::Ready) {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;
    }

    let ready_mode_bounds = visual_cx
        .debug_bounds("composer-cfg-mode")
        .expect("mode selector after turn completion");

    visual_cx.simulate_mouse_down(
        ready_mode_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_up(
        ready_mode_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();
    assert!(
        composer.read_with(visual_cx, |c, _| c.is_mode_dropdown_open_for_test()),
        "permission mode dropdown must unlock after turn completes"
    );
}

#[gpui::test]
async fn queued_prompts_full_controls_edit_reorder_pause_overflow_and_steer(
    cx: &mut TestAppContext,
) {
    use nmd_protocol::chat::{QueuePauseReason, SteeringMode, TranscriptItem, TurnOutcome};
    use tokio::sync::mpsc::UnboundedSender;
    use tokio::sync::oneshot;

    struct BlockingQueueClient {
        events_tx: UnboundedSender<ClientEvent>,
        cancel_signal: Arc<Mutex<Option<oneshot::Sender<()>>>>,
        sent_prompts: Arc<Mutex<Vec<String>>>,
    }

    impl TestAgentClient for BlockingQueueClient {
        fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>> {
            Box::pin(async {
                Ok(InitializeOutcome {
                    agent_name: Some("BlockingQueue".to_string()),
                    agent_version: Some("1.0".to_string()),
                    capabilities: ClientCapabilities {
                        supports_images: true,
                        steering_mode: Some(SteeringMode::CancelRestart),
                        ..ClientCapabilities::default()
                    },
                })
            })
        }

        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let tx = self.events_tx.clone();
            let cancel_signal = Arc::clone(&self.cancel_signal);
            let sent_prompts = Arc::clone(&self.sent_prompts);

            Box::pin(async move {
                sent_prompts.lock().push(submission.text.clone());

                if submission.text == "hold_turn" {
                    let (cancel_tx, cancel_rx) = oneshot::channel();
                    *cancel_signal.lock() = Some(cancel_tx);
                    let _ = tx.send(ClientEvent::AssistantTextDelta {
                        delta: "holding...".to_string(),
                    });
                    let _ = cancel_rx.await;

                    return Ok(PromptOutcome {
                        stop_reason: PromptStopReason::Cancelled,
                        usage: None,
                    });
                }

                let _ = tx.send(ClientEvent::AssistantTextDelta {
                    delta: format!("done:{}", submission.text),
                });

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }

        fn cancel_turn(
            &self,
            _external_chat_id: ExternalChatId,
        ) -> BoxFuture<'_, Result<(), ChatError>> {
            let cancel_signal = Arc::clone(&self.cancel_signal);

            Box::pin(async move {
                if let Some(tx) = cancel_signal.lock().take() {
                    let _ = tx.send(());
                }
                Ok(())
            })
        }
    }

    init_test_app(cx);
    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");
    let sent_prompts = Arc::new(Mutex::new(Vec::new()));
    let sent_prompts_for_factory = Arc::clone(&sent_prompts);

    let factory = simple_client_factory(move |events_tx| BlockingQueueClient {
        events_tx,
        cancel_signal: Arc::new(Mutex::new(None)),
        sent_prompts: Arc::clone(&sent_prompts_for_factory),
    });
    let bridge = AppRuntime::open_in_memory_with_factory(data_dir.path(), Some(factory))
        .expect("in-memory bridge");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let workspace = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            project_dir.path().to_string_lossy().to_string(),
            Some("Queue UI WS".to_string()),
            cx,
        )
        .expect("add workspace")
    });

    let provider_id = store.read_with(visual_cx, |s, _| {
        s.default_provider().expect("default provider").id.clone()
    });

    let chat = store.update(visual_cx, |s, cx| {
        s.create_chat(
            Some(workspace.id.clone()),
            Some(provider_id),
            Some("Queue UI Chat".to_string()),
            cx,
        )
        .expect("create chat")
    });

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    let chat_view = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat view")
    });

    // 1. Start a blocking turn so subsequent submissions enqueue.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("hold_turn", window, cx);
        composer.submit_current(window, cx);
    });

    for _ in 0..120 {
        visual_cx.run_until_parked();

        if chat_view.read_with(visual_cx, |pane, _| {
            pane.slots().phase == ChatPhase::Prompting
        }) {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert_eq!(
        chat_view.read_with(visual_cx, |pane, _| pane.slots().phase),
        ChatPhase::Prompting
    );

    // 2. Queue 5 prompts sequentially so concurrent Tokio tasks cannot reorder enqueue order.
    for (idx, text) in ["q1", "q2", "q3", "q4", "q5"].into_iter().enumerate() {
        let expected_len = idx + 1;
        composer.update_in(visual_cx, |composer, window, cx| {
            composer.set_draft_text(text, window, cx);
            composer.submit_current(window, cx);
        });

        for _ in 0..80 {
            visual_cx.run_until_parked();

            if chat_view.read_with(visual_cx, |pane, _| {
                pane.slots().queued_prompts.as_ref().map(Vec::len) == Some(expected_len)
            }) {
                break;
            }

            visual_cx
                .background_executor
                .timer(Duration::from_millis(15))
                .await;
        }
    }

    wait_until(visual_cx, 40, 15, |visual_cx| {
        visual_cx.debug_bounds("queued-show-more").is_some()
    })
    .await;

    let queued_texts: Vec<String> = chat_view.read_with(visual_cx, |pane, _| {
        pane.slots()
            .queued_prompts
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|item| item.text.clone())
            .collect()
    });
    assert_eq!(queued_texts, vec!["q1", "q2", "q3", "q4", "q5"]);

    assert!(visual_cx.debug_bounds("queued-row:3").is_some());
    assert!(
        visual_cx.debug_bounds("queued-row:4").is_none(),
        "5th queued row must stay collapsed until expanded"
    );
    click_debug(visual_cx, "queued-show-more");
    assert!(
        visual_cx.debug_bounds("queued-row:4").is_some(),
        "5th queued row must appear after expanding"
    );

    // 3. Manual Pause -> verify QueuePauseReason::Manual and Resume button appears.
    click_debug_no_park(visual_cx, "queued-pause");

    for _ in 0..40 {
        visual_cx.run_until_parked();

        if visual_cx.debug_bounds("queued-resume").is_some()
            && chat_view.read_with(visual_cx, |pane, _| {
                pane.slots().queue_paused_reason == Some(QueuePauseReason::Manual)
            })
        {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert_eq!(
        chat_view.read_with(visual_cx, |pane, _| pane.slots().queue_paused_reason),
        Some(QueuePauseReason::Manual)
    );

    // 4. Move item #2 ("q2") up to index 0.
    click_debug_no_park(visual_cx, "queued-up:1");

    for _ in 0..40 {
        visual_cx.run_until_parked();

        let first_text = chat_view.read_with(visual_cx, |pane, _| {
            pane.slots()
                .queued_prompts
                .as_ref()
                .and_then(|q| q.first())
                .map(|i| i.text.clone())
        });

        if first_text.as_deref() == Some("q2") {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert_eq!(
        chat_view.read_with(visual_cx, |pane, _| {
            pane.slots()
                .queued_prompts
                .as_ref()
                .and_then(|q| q.first())
                .map(|i| i.text.clone())
        }),
        Some("q2".to_string())
    );

    // 5. Type an unsent draft, edit queued row 0 ("q2"), save, and verify stashed draft restored.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("unsent draft", window, cx);
    });
    visual_cx.run_until_parked();
    click_debug_no_park(visual_cx, "queued-edit:0");

    for _ in 0..40 {
        visual_cx.run_until_parked();

        if visual_cx.debug_bounds("queued-editing-banner").is_some()
            && chat_view.read_with(visual_cx, |pane, _| {
                pane.slots()
                    .queued_prompts
                    .as_ref()
                    .and_then(|q| q.first())
                    .and_then(|i| i.editing)
                    == Some(true)
            })
        {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "q2"
    );
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("q2 updated", window, cx);
    });
    visual_cx.run_until_parked();
    click_debug_no_park(visual_cx, "queued-editing-save");

    for _ in 0..40 {
        visual_cx.run_until_parked();

        let first = chat_view.read_with(visual_cx, |pane, _| {
            pane.slots()
                .queued_prompts
                .as_ref()
                .and_then(|q| q.first())
                .cloned()
        });

        if first
            .as_ref()
            .is_some_and(|i| i.text == "q2 updated" && i.editing == Some(false))
        {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(visual_cx.debug_bounds("queued-editing-banner").is_none());
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "unsent draft",
        "saving a queued edit must restore the stashed composer draft"
    );

    // 6. Edit row 1 ("q1") then cancel -> stashed draft restored and item unlocked.
    click_debug(visual_cx, "queued-edit:1");
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "q1"
    );
    click_debug_no_park(visual_cx, "queued-editing-cancel");

    for _ in 0..40 {
        visual_cx.run_until_parked();

        if visual_cx.debug_bounds("queued-editing-banner").is_none()
            && chat_view.read_with(visual_cx, |pane, _| {
                pane.slots()
                    .queued_prompts
                    .as_ref()
                    .and_then(|q| q.get(1))
                    .and_then(|i| i.editing)
                    == Some(false)
            })
        {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "unsent draft"
    );

    // 7. Steer row 0 ("q2 updated") while Turn 1 is blocking (queue stays manually paused for rest).
    click_debug_no_park(visual_cx, "queued-steer:0");

    for _ in 0..120 {
        visual_cx.run_until_parked();

        let done_turns = chat_view.read_with(visual_cx, |pane, _| {
            pane.items()
                .iter()
                .filter(|item| matches!(item, TranscriptItem::TurnStatus(_)))
                .count()
        });

        if done_turns >= 2
            && chat_view.read_with(visual_cx, |pane, _| pane.slots().phase == ChatPhase::Ready)
        {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    let captured = sent_prompts.lock().clone();
    assert_eq!(captured, vec!["hold_turn", "q2 updated"]);

    let turn1_cancelled = chat_view.read_with(visual_cx, |pane, _| {
        pane.items().iter().any(|item| {
            matches!(
                item,
                TranscriptItem::TurnStatus(status)
                    if status.turn == 1 && status.status == TurnOutcome::Cancelled
            )
        })
    });
    assert!(turn1_cancelled, "steered turn must cancel Turn 1 cleanly");

    // 4 remaining items stay manually paused; clicking Clear removes them all.
    assert_eq!(
        chat_view.read_with(visual_cx, |pane, _| {
            pane.slots().queued_prompts.as_ref().map(Vec::len)
        }),
        Some(4)
    );

    click_debug_no_park(visual_cx, "queued-clear");

    for _ in 0..40 {
        visual_cx.run_until_parked();

        if chat_view.read_with(visual_cx, |pane, _| {
            pane.slots().queued_prompts.as_ref().map(Vec::len) == Some(0)
        }) {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    let _ = chat;

    assert_eq!(
        chat_view.read_with(visual_cx, |pane, _| {
            pane.slots().queued_prompts.as_ref().map(Vec::len)
        }),
        Some(0)
    );
    assert_eq!(
        chat_view.read_with(visual_cx, |pane, _| pane.slots().queue_paused_reason),
        None
    );
}

#[gpui::test]
async fn prompt_cache_expiry_shows_banner_and_confirms_before_sending(cx: &mut TestAppContext) {
    struct CacheConfirmClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        sent_prompts: Arc<Mutex<Vec<String>>>,
    }

    impl TestAgentClient for CacheConfirmClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let events_tx = self.events_tx.clone();
            let sent_prompts = Arc::clone(&self.sent_prompts);

            Box::pin(async move {
                sent_prompts.lock().push(submission.text.clone());
                let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                    delta: format!("Echo: {}", submission.text),
                });

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }
    }

    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let ws_dir = TempDir::new().expect("ws dir");
    let sent_prompts = Arc::new(Mutex::new(Vec::new()));
    let sent_prompts_for_factory = Arc::clone(&sent_prompts);
    let factory = simple_client_factory(move |events_tx| CacheConfirmClient {
        events_tx,
        sent_prompts: Arc::clone(&sent_prompts_for_factory),
    });
    let bridge = AppRuntime::open_in_memory_with_factory(data_dir.path(), Some(factory))
        .expect("in-memory bridge");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());
    let overlays = view.read_with(visual_cx, |v, _| v.overlays().clone());

    let ws = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            ws_dir.path().to_string_lossy().to_string(),
            Some("Cache Lab".to_string()),
            cx,
        )
        .expect("add workspace")
    });

    let claude_id = ProviderId::from("claude");

    // Configure 5-minute prompt cache TTL on Claude provider.
    store
        .update(visual_cx, |s, cx| {
            let mut provider = s
                .provider_by_id(&claude_id)
                .expect("claude provider")
                .clone();
            provider.prompt_cache_ttl = Some(PromptCacheTtl::FiveMinutes);
            s.save_provider(provider, cx)
        })
        .await
        .expect("save claude prompt cache ttl");

    let chat = store.update(visual_cx, |s, cx| {
        s.create_chat(
            Some(ws.id.clone()),
            Some(claude_id.clone()),
            Some("Cache Chat".to_string()),
            cx,
        )
        .expect("create chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, composer) = view.read_with(visual_cx, |v, cx| {
        let ws_view = v.workspace_view().read(cx);
        (
            ws_view.active_chat_view().expect("active chat view"),
            ws_view.composer_view().clone(),
        )
    });

    // 1. Fresh chat with no prior model activity does not show the expired banner.
    assert!(
        !composer.read_with(visual_cx, |c, _| c
            .is_cache_expired_banner_visible_for_test()),
        "brand new chat must not show cache expired banner"
    );
    assert!(
        visual_cx
            .debug_bounds("composer-cache-expired-banner")
            .is_none()
    );

    // 2. Recent activity (1 minute ago < 5m TTL) stays non-expired.
    let recent_ts = now_ms().saturating_sub(60_000);

    chat_view.update(visual_cx, |pane, cx| {
        let mut slots = pane.slots().clone();
        slots.last_model_activity_at_ms = Some(recent_ts);

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat.chat_id.clone(),
                cursor: ViewCursor::default(),
                items: Vec::new(),
                slots,
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(
        !composer.read_with(visual_cx, |c, _| c
            .is_cache_expired_banner_visible_for_test()),
        "activity within TTL must not show cache expired banner"
    );

    let baseline_height = composer.read_with(visual_cx, |c, cx| c.desired_height(cx));

    // 3. Stale activity (10 minutes ago > 5m TTL) surfaces the warning banner and grows height.
    let stale_ts = now_ms().saturating_sub(10 * 60_000);

    chat_view.update(visual_cx, |pane, cx| {
        let mut slots = pane.slots().clone();
        slots.last_model_activity_at_ms = Some(stale_ts);

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat.chat_id.clone(),
                cursor: ViewCursor::default(),
                items: Vec::new(),
                slots,
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(
        composer.read_with(visual_cx, |c, _| c
            .is_cache_expired_banner_visible_for_test()),
        "activity older than TTL must display cache expired banner"
    );
    assert!(
        visual_cx
            .debug_bounds("composer-cache-expired-banner")
            .is_some(),
        "cache expired banner element must be rendered"
    );

    let expired_height = composer.read_with(visual_cx, |c, cx| c.desired_height(cx));
    assert!(
        expired_height > baseline_height,
        "expired banner must reserve additional vertical composer height"
    );

    // 4. Submitting while expired intercepts send, preserves draft, and opens warning confirmation.
    composer.update_in(visual_cx, |c, window, cx| {
        c.set_draft_text("Continue refactor", window, cx);
        c.submit_current(window, cx);
    });
    visual_cx.run_until_parked();

    assert!(
        overlays.read_with(visual_cx, |o, _| o.is_confirm_open()),
        "expired cache submit must open confirmation modal"
    );
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "Continue refactor",
        "draft must stay intact while awaiting confirmation"
    );
    assert!(
        sent_prompts.lock().is_empty(),
        "prompt must not be dispatched before confirmation"
    );

    // 5. Cancelling confirmation dismisses dialog while preserving the draft.
    click_debug_no_park(visual_cx, "confirm-cancel:confirm-cache-expired-send");
    visual_cx
        .background_executor
        .advance_clock(OverlayMotion::DIALOG_EXIT_DURATION + Duration::from_millis(50));
    visual_cx.run_until_parked();
    assert!(!overlays.read_with(visual_cx, |o, _| o.is_confirm_open()));
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "Continue refactor"
    );
    assert!(sent_prompts.lock().is_empty());

    // 6. Confirming sends the prompt, clears the draft, and refreshes model activity on completion.
    composer.update_in(visual_cx, |c, window, cx| {
        c.submit_current(window, cx);
    });
    visual_cx.run_until_parked();
    click_debug_no_park(visual_cx, "confirm-ok:confirm-cache-expired-send");

    for _ in 0..80 {
        visual_cx.run_until_parked();

        let turn_completed = chat_view.read_with(visual_cx, |pane, _| {
            pane.slots().phase == ChatPhase::Ready
                && pane
                    .slots()
                    .last_model_activity_at_ms
                    .is_some_and(|ts| ts > stale_ts)
        });

        if !sent_prompts.lock().is_empty() && turn_completed {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert_eq!(
        sent_prompts.lock().as_slice(),
        &["Continue refactor".to_string()]
    );
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "",
        "draft must clear once confirmed send proceeds"
    );
    assert_eq!(
        chat_view.read_with(visual_cx, |pane, _| pane.slots().phase),
        ChatPhase::Ready,
        "confirmed turn must settle back to Ready"
    );
    assert!(
        chat_view.read_with(visual_cx, |pane, _| {
            pane.slots()
                .last_model_activity_at_ms
                .is_some_and(|ts| ts > stale_ts)
        }),
        "completing a fresh turn must advance last_model_activity_at_ms"
    );
    assert!(
        !composer.read_with(visual_cx, |c, _| c
            .is_cache_expired_banner_visible_for_test()),
        "completing a fresh turn must update last_model_activity_at_ms and clear expired banner"
    );
}

#[gpui::test]
async fn composer_queue_expand_drag_reorder_up_edit_and_alternate_submit(cx: &mut TestAppContext) {
    init_test_app(cx);
    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");
    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("QueueInteractions".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Queue Test".to_string()),
                cx,
            )
            .expect("create chat")
    });

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    let captured_moves: Arc<Mutex<Vec<(String, isize)>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_submits: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_steers: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let moves_clone = Arc::clone(&captured_moves);
    let submits_clone = Arc::clone(&captured_submits);
    let steers_clone = Arc::clone(&captured_steers);

    let _sub = visual_cx.update(|_window, cx| {
        cx.subscribe(&composer, move |_composer, event, _cx| match event {
            ComposerEvent::MoveQueuedPrompt { item_id, delta } => {
                moves_clone.lock().push((item_id.clone(), *delta));
            }
            ComposerEvent::SubmitPrompt { text, steer, .. } => {
                submits_clone.lock().push((text.clone(), *steer));
            }
            ComposerEvent::SteerQueuedPrompt(item_id) => {
                steers_clone.lock().push(item_id.clone());
            }
            _ => {}
        })
    });

    let long_multiline = "Line 1: review the parser edge cases carefully\nLine 2: also inspect the error recovery table and add regression tests for empty blocks";
    assert!(is_queued_item_expandable(long_multiline));
    assert!(!is_queued_item_expandable("short queued prompt"));
    let provider_id = store.read_with(visual_cx, |s, _| {
        s.providers().first().expect("provider").id.clone()
    });

    let slots = ViewSlots {
        phase: ChatPhase::Prompting,
        queued_prompts: Some(vec![
            QueuedPromptItem {
                id: "q1".to_string(),
                text: long_multiline.to_string(),
                async_question_message_id: None,
                attachments: Vec::new(),
                references: None,
                created_at_ms: 1,
                editing: Some(false),
            },
            QueuedPromptItem {
                id: "q2".to_string(),
                text: "short queued prompt".to_string(),
                async_question_message_id: None,
                attachments: Vec::new(),
                references: None,
                created_at_ms: 2,
                editing: Some(false),
            },
            QueuedPromptItem {
                id: "q3".to_string(),
                text: "last queued prompt".to_string(),
                async_question_message_id: None,
                attachments: Vec::new(),
                references: None,
                created_at_ms: 3,
                editing: Some(false),
            },
        ]),
        ..ViewSlots::default()
    };

    composer.update(visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id.clone(),
                ProviderType::Claude,
                true,
                &slots,
                false,
            )
            .with_chat_id(chat.chat_id.clone()),
            cx,
        );
    });

    visual_cx.run_until_parked();

    // 1. Drag handles appear when queue has >1 items; expand toggle only appears on long/multiline row.
    assert!(visual_cx.debug_bounds("queued-drag-handle:0").is_some());
    assert!(visual_cx.debug_bounds("queued-expand:0").is_some());
    assert!(visual_cx.debug_bounds("queued-expand:1").is_none());
    assert!(visual_cx.debug_bounds("queued-expanded-body:0").is_none());
    let collapsed_height = composer.read_with(visual_cx, |c, cx| c.desired_height(cx));
    click_debug(visual_cx, "queued-expand:0");
    assert!(composer.read_with(visual_cx, |c, cx| {
        c.queued_panel().read(cx).is_expanded("q1")
    }));
    assert!(visual_cx.debug_bounds("queued-expanded-body:0").is_some());

    let expanded_height = composer.read_with(visual_cx, |c, cx| c.desired_height(cx));
    assert!(
        expanded_height > collapsed_height,
        "expanding a multiline queued row must grow composer height"
    );

    click_debug(visual_cx, "queued-expand:0");
    assert!(!composer.read_with(visual_cx, |c, cx| {
        c.queued_panel().read(cx).is_expanded("q1")
    }));
    assert!(visual_cx.debug_bounds("queued-expanded-body:0").is_none());
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.desired_height(cx)),
        collapsed_height
    );

    // 2. Drag-and-drop reorder emits exact delta from source to target index.
    composer.update(visual_cx, |composer, cx| {
        composer.queued_panel().update(cx, |panel, cx| {
            panel.handle_drop("q1", 2, cx);
            panel.handle_drop("q3", 0, cx);
        });
    });

    visual_cx.run_until_parked();
    assert_eq!(
        captured_moves.lock().as_slice(),
        &[("q1".to_string(), 2), ("q3".to_string(), -2)]
    );

    // 3. Pressing Up on empty composer edits the last queued prompt.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("", window, cx);
        window.focus(&composer.input_focus_handle(cx), cx);
    });
    visual_cx.run_until_parked();
    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, _| c
            .editing_queued_id_for_test()
            .map(str::to_string)),
        Some("q3".to_string())
    );
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "last queued prompt"
    );

    // Escape cancels queued edit and restores empty draft.
    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();
    assert!(composer.read_with(visual_cx, |c, _| c.editing_queued_id_for_test().is_none()));
    assert_eq!(composer.read_with(visual_cx, |c, cx| c.draft_text(cx)), "");

    // 4. Mod+Shift+Enter toggles opposite busy submit behavior (Queue <-> Steer) and steers #1 when empty.
    let alt_submit_keystroke = if cfg!(target_os = "macos") {
        "cmd-shift-enter"
    } else {
        "ctrl-shift-enter"
    };

    store.update(visual_cx, |store, cx| {
        store.patch_preferences(
            AppPreferencesPatch {
                busy_submit_behavior: Some(BusySubmitBehavior::Queue),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("urgent interrupt", window, cx);
        window.focus(&composer.input_focus_handle(cx), cx);
    });

    visual_cx.run_until_parked();
    visual_cx.simulate_keystrokes(alt_submit_keystroke);
    visual_cx.run_until_parked();

    store.update(visual_cx, |store, cx| {
        store.patch_preferences(
            AppPreferencesPatch {
                busy_submit_behavior: Some(BusySubmitBehavior::Steer),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("queue instead of steer", window, cx);
        window.focus(&composer.input_focus_handle(cx), cx);
    });
    visual_cx.run_until_parked();
    visual_cx.simulate_keystrokes(alt_submit_keystroke);
    visual_cx.run_until_parked();

    assert_eq!(
        captured_submits.lock().as_slice(),
        &[
            ("urgent interrupt".to_string(), true),
            ("queue instead of steer".to_string(), false),
        ]
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id,
                ProviderType::Claude,
                true,
                &slots,
                false,
            )
            .with_chat_id(chat.chat_id.clone()),
            cx,
        );

        composer.set_draft_text("", window, cx);
        window.focus(&composer.input_focus_handle(cx), cx);
    });

    visual_cx.run_until_parked();
    visual_cx.simulate_keystrokes(alt_submit_keystroke);
    visual_cx.run_until_parked();
    assert_eq!(captured_steers.lock().as_slice(), &["q1".to_string()]);
}
