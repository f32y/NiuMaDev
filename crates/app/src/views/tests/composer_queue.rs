use std::fs;
use std::sync::Arc;

use gpui::{Modifiers, MouseButton, TestAppContext};
use gpui_tokio::Tokio;
use nmd_base::id::ProviderId;
use nmd_chat::agent_client::{ClientCapabilities, ClientEvent, TranscriptEvent};
use nmd_chat::test_support::{ScriptedAgentClient, ScriptedAgentFactoryExt, TurnScript};
use nmd_protocol::chat::{
    ChatConfigOption, ChatPhase, ConfigSelectOption, QueuePauseReason, SteeringMode,
    TranscriptItem, TurnOutcome,
};
use nmd_protocol::provider::{DiscoveredProviderModel, ModelOptionChoice, ModelOptionDescriptor};
use parking_lot::Mutex;
use tempfile::TempDir;
use tokio::sync::oneshot;

use super::super::test_support::{AppTestHarness, wait_until};
use super::helpers::{RecordingClientSpec, recording_option_client_factory};
use crate::views::composer_view::ComposerEvent;

#[gpui::test]
async fn new_chat_shows_prestart_selectors_queues_options_and_locks_mode_while_working(
    cx: &mut TestAppContext,
) {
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

    let factory = recording_option_client_factory(RecordingClientSpec {
        external_chat_id: "ext-prestart-1",
        capabilities: ClientCapabilities {
            supports_images: true,
            ..ClientCapabilities::default()
        },
        initial_options: live_initial_options,
        call_log: Arc::clone(&call_log),
        reply_text: "Working on request...",
        emit_config_updates: false,
        reject_non_start_open: true,
        turn_release: Some(Arc::new(Mutex::new(Some(release_rx)))),
    });

    let mut h = AppTestHarness::builder().with_factory(factory).mount(cx);
    let workspace_dir = h.temp_dir.path().join("prestart-repo");
    fs::create_dir_all(&workspace_dir).expect("create workspace dir");

    h.wait_ready().await;

    let store = h.store();
    let composer = h.composer();

    let ws_id = store.update(h.visual_cx, |s, cx| {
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
        .update(h.visual_cx, |s, cx| {
            s.create_chat(Some(ws_id), Some(ProviderId::from("claude")), None, cx)
                .expect("create new chat")
        })
        .chat_id;

    h.visual_cx.run_until_parked();

    // Before the provider launches, both Mode (with Full access) and Model selectors render immediately.
    assert!(!h.runtime.is_chat_live(&chat_id));
    let mode_bounds = h
        .bounds("composer-cfg-mode")
        .expect("permission mode selector must render immediately on new chat");
    let model_bounds = h
        .bounds("composer-model-select")
        .expect("model selector must render immediately on new chat");
    assert!(mode_bounds.origin.x < model_bounds.origin.x);

    let has_full_access = composer.read_with(h.visual_cx, |c, _| {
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
    composer.update(h.visual_cx, |_composer, cx| {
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

    h.visual_cx.run_until_parked();
    assert!(
        call_log.lock().is_empty(),
        "provider must not be started just from queuing pre-start options"
    );

    let queued_snapshot: Vec<(String, String)> = composer.read_with(h.visual_cx, |c, _| {
        c.session_config_options()
            .iter()
            .map(|opt| (opt.id.clone(), opt.current_value.clone()))
            .collect()
    });
    assert!(queued_snapshot.contains(&("mode".to_string(), "plan".to_string())));
    assert!(queued_snapshot.contains(&("model".to_string(), "claude-opus-4".to_string())));
    assert!(queued_snapshot.contains(&("thought_level".to_string(), "max".to_string())));

    // First prompt starts the provider, flushes queued options in order, then sends the prompt.
    composer.update(h.visual_cx, |_composer, cx| {
        cx.emit(ComposerEvent::SubmitPrompt {
            text: "hello".to_string(),
            attachments: Vec::new(),
            references: Vec::new(),
            steer: false,
        });
    });

    wait_until(h.visual_cx, 80, 10, |_visual_cx| {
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
    wait_until(h.visual_cx, 40, 10, |vcx| {
        store.read_with(vcx, |s, _| s.active_chat().map(|chat| chat.phase))
            == Some(ChatPhase::Prompting)
    })
    .await;

    let working_mode_bounds = h
        .bounds("composer-cfg-mode")
        .expect("mode selector remains visible while disabled");

    h.visual_cx.simulate_mouse_down(
        working_mode_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    h.visual_cx.simulate_mouse_up(
        working_mode_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    h.visual_cx.run_until_parked();
    assert!(
        !composer.read_with(h.visual_cx, |c, _| c.is_mode_dropdown_open_for_test()),
        "permission mode dropdown must stay closed while agent is working"
    );
    let live_runtime = h.runtime.chat_runtime().expect("live runtime");

    let busy_set_mode_result = h
        .visual_cx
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

    wait_until(h.visual_cx, 80, 10, |vcx| {
        store.read_with(vcx, |s, _| s.active_chat().map(|chat| chat.phase))
            == Some(ChatPhase::Ready)
    })
    .await;

    let ready_mode_bounds = h
        .bounds("composer-cfg-mode")
        .expect("mode selector after turn completion");

    h.visual_cx.simulate_mouse_down(
        ready_mode_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    h.visual_cx.simulate_mouse_up(
        ready_mode_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    h.visual_cx.run_until_parked();
    assert!(
        composer.read_with(h.visual_cx, |c, _| c.is_mode_dropdown_open_for_test()),
        "permission mode dropdown must unlock after turn completes"
    );
}

#[gpui::test]
async fn queued_prompts_full_controls_edit_reorder_pause_overflow_and_steer(
    cx: &mut TestAppContext,
) {
    let (factory, handle) = ScriptedAgentClient::builder()
        .capabilities(ClientCapabilities {
            supports_images: true,
            steering_mode: Some(SteeringMode::CancelRestart),
            ..ClientCapabilities::default()
        })
        .on_next_turn(TurnScript::HoldUntilLatch {
            on_start: vec![ClientEvent::main_transcript(
                TranscriptEvent::AssistantTextDelta("holding...".to_string()),
            )],
        })
        .default_turn(|sub| TurnScript::Reply(format!("done:{}", sub.text)))
        .build_factory();

    let mut h = AppTestHarness::with_factory(factory, cx);
    h.wait_ready().await;
    let project_dir = TempDir::new().expect("project dir");
    let store = h.store();
    let provider_id = store.read_with(h.visual_cx, |s, _| {
        s.default_provider().expect("default provider").id.clone()
    });

    let (_ws, _chat) = h.create_workspace_and_chat(
        project_dir.path(),
        Some("Queue UI WS"),
        Some(provider_id),
        Some("Queue UI Chat"),
    );

    let composer = h.composer();
    let chat_view = h.active_chat_view();

    // 1. Start a blocking turn so subsequent submissions enqueue.
    h.submit_prompt("hold_turn");
    h.wait_active_phase(ChatPhase::Prompting).await;

    // 2. Queue 5 prompts sequentially.
    for (idx, text) in ["q1", "q2", "q3", "q4", "q5"].into_iter().enumerate() {
        let expected_len = idx + 1;
        h.submit_prompt(text);

        assert!(
            wait_until(h.visual_cx, 80, 15, |vcx| {
                chat_view.read_with(vcx, |pane, _| {
                    pane.slots().queued_prompts.as_ref().map(Vec::len) == Some(expected_len)
                })
            })
            .await
        );
    }

    h.wait_visible("queued-show-more").await;

    let queued_texts: Vec<String> = chat_view.read_with(h.visual_cx, |pane, _| {
        pane.slots()
            .queued_prompts
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|item| item.text.clone())
            .collect()
    });
    assert_eq!(queued_texts, vec!["q1", "q2", "q3", "q4", "q5"]);
    assert!(h.bounds("queued-row:3").is_some());
    assert!(h.bounds("queued-row:4").is_none());

    h.click("queued-show-more");
    assert!(h.bounds("queued-row:4").is_some());

    // 3. Manual Pause -> QueuePauseReason::Manual + Resume button.
    h.click_no_park("queued-pause");

    assert!(
        wait_until(h.visual_cx, 40, 15, |vcx| {
            vcx.debug_bounds("queued-resume").is_some()
                && chat_view.read_with(vcx, |pane, _| {
                    pane.slots().queue_paused_reason == Some(QueuePauseReason::Manual)
                })
        })
        .await
    );

    // 4. Move item #2 ("q2") up to index 0.
    h.click_no_park("queued-up:1");

    assert!(
        wait_until(h.visual_cx, 40, 15, |vcx| {
            chat_view.read_with(vcx, |pane, _| {
                pane.slots()
                    .queued_prompts
                    .as_ref()
                    .and_then(|q| q.first())
                    .is_some_and(|i| i.text == "q2")
            })
        })
        .await
    );

    // 5. Type unsent draft, edit queued row 0 ("q2"), save, verify stashed draft restored.
    composer.update_in(h.visual_cx, |c, window, cx| {
        c.set_draft_text("unsent draft", window, cx);
    });
    h.visual_cx.run_until_parked();
    h.click_no_park("queued-edit:0");

    assert!(
        wait_until(h.visual_cx, 40, 15, |vcx| {
            vcx.debug_bounds("queued-editing-banner").is_some()
                && chat_view.read_with(vcx, |pane, _| {
                    pane.slots()
                        .queued_prompts
                        .as_ref()
                        .and_then(|q| q.first())
                        .and_then(|i| i.editing)
                        == Some(true)
                })
        })
        .await
    );
    assert_eq!(
        composer.read_with(h.visual_cx, |c, cx| c.draft_text(cx)),
        "q2"
    );

    composer.update_in(h.visual_cx, |c, window, cx| {
        c.set_draft_text("q2 updated", window, cx);
    });
    h.visual_cx.run_until_parked();
    h.click_no_park("queued-editing-save");

    assert!(
        wait_until(h.visual_cx, 40, 15, |vcx| {
            chat_view.read_with(vcx, |pane, _| {
                pane.slots()
                    .queued_prompts
                    .as_ref()
                    .and_then(|q| q.first())
                    .is_some_and(|i| i.text == "q2 updated" && i.editing == Some(false))
            })
        })
        .await
    );
    assert!(h.bounds("queued-editing-banner").is_none());
    assert_eq!(
        composer.read_with(h.visual_cx, |c, cx| c.draft_text(cx)),
        "unsent draft"
    );

    // 6. Edit row 1 ("q1") then cancel -> stashed draft restored and item unlocked.
    h.click("queued-edit:1");
    assert_eq!(
        composer.read_with(h.visual_cx, |c, cx| c.draft_text(cx)),
        "q1"
    );
    h.click_no_park("queued-editing-cancel");

    assert!(
        wait_until(h.visual_cx, 40, 15, |vcx| {
            vcx.debug_bounds("queued-editing-banner").is_none()
                && chat_view.read_with(vcx, |pane, _| {
                    pane.slots()
                        .queued_prompts
                        .as_ref()
                        .and_then(|q| q.get(1))
                        .and_then(|i| i.editing)
                        == Some(false)
                })
        })
        .await
    );
    assert_eq!(
        composer.read_with(h.visual_cx, |c, cx| c.draft_text(cx)),
        "unsent draft"
    );

    // 7. Steer row 0 ("q2 updated") while Turn 1 is blocking.
    let latch = handle.next_latch().await;
    h.click_no_park("queued-steer:0");
    assert!(wait_until(h.visual_cx, 40, 10, |_| latch.is_cancelled()).await);
    latch.cancel();

    assert!(
        wait_until(h.visual_cx, 120, 15, |vcx| {
            chat_view.read_with(vcx, |pane, _| {
                pane.items()
                    .iter()
                    .filter(|item| matches!(item, TranscriptItem::TurnStatus(_)))
                    .count()
                    >= 2
                    && pane.slots().phase == ChatPhase::Ready
            })
        })
        .await
    );

    let captured: Vec<String> = handle
        .recorded_prompts()
        .into_iter()
        .map(|p| p.text)
        .collect();

    assert_eq!(captured, vec!["hold_turn", "q2 updated"]);
    assert!(chat_view.read_with(h.visual_cx, |pane, _| {
        pane.items().iter().any(|item| {
            matches!(
                item,
                TranscriptItem::TurnStatus(status)
                    if status.turn == 1 && status.status == TurnOutcome::Cancelled
            )
        })
    }));
    assert_eq!(
        chat_view.read_with(h.visual_cx, |pane, _| {
            pane.slots().queued_prompts.as_ref().map(Vec::len)
        }),
        Some(4)
    );

    h.click_no_park("queued-clear");

    assert!(
        wait_until(h.visual_cx, 40, 15, |vcx| {
            chat_view.read_with(vcx, |pane, _| {
                pane.slots().queued_prompts.as_ref().map(Vec::len) == Some(0)
            })
        })
        .await
    );
    assert_eq!(
        chat_view.read_with(h.visual_cx, |pane, _| pane.slots().queue_paused_reason),
        None
    );
}
