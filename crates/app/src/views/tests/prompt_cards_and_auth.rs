use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use gpui::{Modifiers, TestAppContext, point, px};
use nmd_base::id::{ExternalChatId, ProviderId, ToolCallId};
use nmd_chat::agent_client::{
    BoxFuture, ClientCapabilities, ClientEvent, InitializeOutcome, PermissionDecision,
    PromptOutcome, PromptStopReason, PromptSubmission, QuestionDecision, ToolCallUpdateData,
    UrlDecision,
};
use nmd_chat::error::ChatError;
use nmd_chat::test_support::{TestAgentClient, simple_client_factory};
use nmd_chat_ui::{ChatViewEvent, PreparedRow};
use nmd_protocol::chat::{
    ChatConfigOption, ChatPhase, PermissionOption, PermissionOptionType, PermissionPrompt,
    PlanStep, PlanStepStatus, QuestionField, QuestionFieldType, QuestionOption, QuestionPrompt,
    QuestionPromptSource, ToolCallStatus, ToolCallType, UrlPrompt,
};
use nmd_storage::mcp::McpServerConfig;
use nmd_ui::CollapsibleMotion;
use parking_lot::Mutex;
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::{mpsc, oneshot};

use super::super::settings_dialog::SettingsSection;
use super::super::test_support::{
    click_debug, click_debug_no_park, init_test_app, mount_main_view_raw, pump_until,
    wait_for_runtime, wait_until,
};
use crate::app_runtime::AppRuntime;

#[derive(Default)]
struct InteractiveOutcomes {
    permission: Option<PermissionDecision>,
    question: Option<QuestionDecision>,
    url: Option<UrlDecision>,
    prompt_count: usize,
}

struct MockInteractiveClient {
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    outcomes: Arc<Mutex<InteractiveOutcomes>>,
    finish_signal: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
}

impl TestAgentClient for MockInteractiveClient {
    fn send_prompt(
        &self,
        _external_chat_id: ExternalChatId,
        _submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
        let tx = self.events_tx.clone();
        let outcomes = Arc::clone(&self.outcomes);
        let finish_signal = Arc::clone(&self.finish_signal);

        Box::pin(async move {
            outcomes.lock().prompt_count += 1;

            let _ = tx.send(ClientEvent::PlanUpdated(vec![
                PlanStep {
                    content: "Inspect command".to_string(),
                    status: PlanStepStatus::Completed,
                    priority: None,
                },
                PlanStep {
                    content: "Await confirmation".to_string(),
                    status: PlanStepStatus::InProgress,
                    priority: None,
                },
            ]));

            let _ = tx.send(ClientEvent::ToolCallStarted {
                tool_call_id: ToolCallId::from("tc-perm-1"),
                name: "run_command".to_string(),
                title: "ls -la".to_string(),
                tool_kind: ToolCallType::Execute,
                status: ToolCallStatus::InProgress,
                locations: Vec::new(),
                input_text: None,
            });

            // 1. Permission approval roundtrip.
            let (perm_tx, perm_rx) = oneshot::channel();

            let _ = tx.send(ClientEvent::PermissionRequested {
                prompt: PermissionPrompt {
                    permission_request_id: "perm-req-1".to_string(),
                    tool_call_id: ToolCallId::from("tc-perm-1"),
                    title: "Run ls -la".to_string(),
                    tool_type: ToolCallType::Execute,
                    is_question: false,
                    raw_input_preview: Some("ls -la".to_string()),
                    options: vec![
                        PermissionOption {
                            option_id: "allow_once".to_string(),
                            name: "Allow once".to_string(),
                            option_type: PermissionOptionType::AllowOnce,
                            warning: None,
                        },
                        PermissionOption {
                            option_id: "reject_once".to_string(),
                            name: "Deny".to_string(),
                            option_type: PermissionOptionType::RejectOnce,
                            warning: None,
                        },
                    ],
                    subagent_id: None,
                    subagent_label: None,
                    mcp_target: None,
                },
                responder: perm_tx,
            });

            let perm_decision = perm_rx.await.unwrap_or(PermissionDecision::Cancelled);
            outcomes.lock().permission = Some(perm_decision);

            // 2. Question form roundtrip.
            let (q_tx, q_rx) = oneshot::channel();

            let _ = tx.send(ClientEvent::QuestionRequested {
                prompt: QuestionPrompt {
                    question_request_id: "q-req-1".to_string(),
                    source: QuestionPromptSource::ElicitationForm,
                    delivery_mode: Default::default(),
                    source_message_id: None,
                    tool_call_id: None,
                    message: Some("Choose deployment target".to_string()),
                    questions: vec![QuestionField {
                        id: "target".to_string(),
                        header: Some("Target".to_string()),
                        prompt: "Select environment".to_string(),
                        input_type: QuestionFieldType::SingleSelect,
                        options: vec![
                            QuestionOption {
                                id: "staging".to_string(),
                                label: "Staging".to_string(),
                                description: Some("Safe preview".to_string()),
                                recommended: Some(true),
                            },
                            QuestionOption {
                                id: "prod".to_string(),
                                label: "Production".to_string(),
                                description: None,
                                recommended: None,
                            },
                        ],
                        required: true,
                        allow_other: false,
                        other_field_id: None,
                        other_placeholder: None,
                        default_value: None,
                        min_length: None,
                        min_items: None,
                        max_items: None,
                    }],
                    subagent_id: None,
                    subagent_label: None,
                },
                responder: q_tx,
            });

            let q_decision = q_rx.await.unwrap_or(QuestionDecision::Cancelled);
            outcomes.lock().question = Some(q_decision);

            // 3. URL elicitation roundtrip.
            let (url_tx, url_rx) = oneshot::channel();

            let _ = tx.send(ClientEvent::UrlRequested {
                prompt: UrlPrompt {
                    elicitation_request_id: "url-req-1".to_string(),
                    elicitation_id: "elicit-1".to_string(),
                    tool_call_id: None,
                    message: "Authorize OAuth sign-in".to_string(),
                    url: "https://example.com/oauth".to_string(),
                    display_host: "example.com".to_string(),
                    subagent_id: None,
                    subagent_label: None,
                },
                responder: url_tx,
            });

            let url_decision = url_rx.await.unwrap_or(UrlDecision::Cancelled);
            outcomes.lock().url = Some(url_decision);

            let _ = tx.send(ClientEvent::ToolCallUpdated(ToolCallUpdateData {
                tool_call_id: ToolCallId::from("tc-perm-1"),
                status: Some(ToolCallStatus::Completed),
                output_text: Some("ok".to_string()),
                exit_code: Some(0),
                ..ToolCallUpdateData::default()
            }));

            let long_reply = (0..50)
                .map(|idx| {
                    format!(
                        "All interactive prompts handled: detailed summary paragraph {idx}.\n\n"
                    )
                })
                .collect::<String>();
            let _ = tx.send(ClientEvent::AssistantTextDelta { delta: long_reply });

            let signal_rx = finish_signal.lock().take();

            if let Some(rx) = signal_rx {
                let _ = rx.await;
            }

            let _ = tx.send(ClientEvent::PlanUpdated(vec![
                PlanStep {
                    content: "Inspect command".to_string(),
                    status: PlanStepStatus::Completed,
                    priority: None,
                },
                PlanStep {
                    content: "Await confirmation".to_string(),
                    status: PlanStepStatus::Completed,
                    priority: None,
                },
            ]));

            Ok(PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            })
        })
    }
}

#[gpui::test]
async fn interactive_permission_question_url_cards_and_plan_bar_roundtrip(cx: &mut TestAppContext) {
    init_test_app(cx);
    let dir = TempDir::new().expect("temp dir");
    let outcomes = Arc::new(Mutex::new(InteractiveOutcomes::default()));
    let (finish_tx, finish_rx) = oneshot::channel();
    let finish_signal = Arc::new(Mutex::new(Some(finish_rx)));
    let outcomes_for_factory = Arc::clone(&outcomes);

    let bridge = AppRuntime::open_in_memory_with_factory(
        dir.path(),
        Some(simple_client_factory(move |events_tx| {
            MockInteractiveClient {
                events_tx,
                outcomes: Arc::clone(&outcomes_for_factory),
                finish_signal: Arc::clone(&finish_signal),
            }
        })),
    )
    .expect("open interactive runtime");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                dir.path().to_string_lossy().to_string(),
                Some("Interactive".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    store.update(visual_cx, |store, cx| {
        store
            .create_chat(Some(ws.id.clone()), None, Some("Prompts".to_string()), cx)
            .expect("create chat");
    });

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Run interactive flow", window, cx);
        composer.submit_current(window, cx);
    });

    // Wait for PermissionPrompt card + PlanBar to render.
    wait_until(visual_cx, 100, 15, |visual_cx| {
        visual_cx.debug_bounds("permission-prompt-card").is_some()
    })
    .await;
    assert!(
        visual_cx.debug_bounds("permission-prompt-card").is_some(),
        "PermissionPromptCard must appear when AwaitingPermission"
    );

    let inline_card_bounds = visual_cx
        .debug_bounds("inline-plan-card")
        .expect("inline PlanCard must appear directly in ChatView once PlanUpdated arrives");
    let inline_step0_bounds = visual_cx
        .debug_bounds("inline-plan-step:0")
        .expect("inline PlanCard step 0 bounds");
    let inline_step1_bounds = visual_cx
        .debug_bounds("inline-plan-step:1")
        .expect("inline PlanCard step 1 bounds");

    assert!(
        visual_cx.debug_bounds("composer-plan-bar").is_none(),
        "sticky PlanBar must stay hidden while inline PlanCard is visible in viewport"
    );

    // Verify WorkGroup reports waiting_approval while permission is pending.
    let waiting_flag = view.read_with(visual_cx, |v, cx| {
        let chat = v
            .workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat");

        chat.read(cx)
            .rows()
            .iter()
            .any(|row| matches!(row.as_ref(), PreparedRow::WorkGroup(wg) if wg.waiting_approval))
    });

    assert!(
        waiting_flag,
        "WorkGroup must show waiting_approval while permission is pending"
    );

    // Approve permission via the Allow once button.
    click_debug_no_park(visual_cx, "permission-opt:allow_once");

    // Wait for QuestionPrompt card to appear.
    wait_until(visual_cx, 100, 15, |visual_cx| {
        visual_cx.debug_bounds("question-prompt-card").is_some()
    })
    .await;
    assert!(visual_cx.debug_bounds("question-prompt-card").is_some());

    assert_eq!(
        outcomes.lock().permission,
        Some(PermissionDecision::Selected {
            option_id: "allow_once".to_string(),
        })
    );

    // Select Production option and submit.
    click_debug(visual_cx, "question-opt:target:prod");

    click_debug_no_park(visual_cx, "question-submit-btn");

    // Wait for UrlPrompt card to appear.
    wait_until(visual_cx, 100, 15, |visual_cx| {
        visual_cx.debug_bounds("url-prompt-card").is_some()
    })
    .await;
    assert!(visual_cx.debug_bounds("url-prompt-card").is_some());
    let mut expected_answers = BTreeMap::new();
    expected_answers.insert("target".to_string(), Value::String("prod".to_string()));

    assert_eq!(
        outcomes.lock().question,
        Some(QuestionDecision::Accepted {
            answers: expected_answers,
        })
    );

    // Decline URL prompt; mock streams a long reply while the turn remains active so PlanBar docks.
    click_debug_no_park(visual_cx, "url-decline-btn");
    wait_until(visual_cx, 100, 15, |visual_cx| {
        outcomes.lock().url.is_some() && visual_cx.debug_bounds("composer-plan-bar").is_some()
    })
    .await;
    assert_eq!(outcomes.lock().url, Some(UrlDecision::Declined));

    assert!(
        visual_cx.debug_bounds("composer-plan-bar").is_some(),
        "sticky PlanBar must dock above composer once inline PlanCard scrolls out of view"
    );
    assert!(
        visual_cx.debug_bounds("composer-plan-steps").is_none(),
        "PlanBar step list must be unmounted while collapsed"
    );

    // Toggle docked PlanBar open and closed with spring reveal transition.
    click_debug(visual_cx, "composer-plan-toggle");

    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));
        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
        visual_cx.run_until_parked();
    }

    assert!(visual_cx.debug_bounds("composer-plan-steps").is_some());

    let docked_bar_bounds = visual_cx
        .debug_bounds("composer-plan-bar")
        .expect("docked PlanBar bounds");
    let docked_step0_bounds = visual_cx
        .debug_bounds("composer-plan-step:0")
        .expect("docked PlanBar step 0 bounds");

    let docked_step1_bounds = visual_cx
        .debug_bounds("composer-plan-step:1")
        .expect("docked PlanBar step 1 bounds");
    let inline_step_pitch = f32::from(inline_step1_bounds.origin.y - inline_step0_bounds.origin.y);
    let docked_step_pitch = f32::from(docked_step1_bounds.origin.y - docked_step0_bounds.origin.y);
    let inline_step_inset_x = f32::from(inline_step0_bounds.origin.x - inline_card_bounds.origin.x);
    let docked_step_inset_x = f32::from(docked_step0_bounds.origin.x - docked_bar_bounds.origin.x);

    assert!(
        (f32::from(docked_step0_bounds.size.height) - f32::from(inline_step0_bounds.size.height))
            .abs()
            <= 0.5,
        "docked PlanBar step height ({:?}) should match inline PlanCard step height ({:?})",
        docked_step0_bounds.size.height,
        inline_step0_bounds.size.height,
    );
    assert!(
        (docked_step_pitch - inline_step_pitch).abs() <= 0.5,
        "docked PlanBar step pitch ({docked_step_pitch}) should match inline PlanCard step pitch ({inline_step_pitch})",
    );
    assert!(
        (docked_step_inset_x - inline_step_inset_x).abs() <= 0.5,
        "docked PlanBar horizontal inset ({docked_step_inset_x}) should match inline PlanCard inset ({inline_step_inset_x})",
    );

    click_debug(visual_cx, "composer-plan-toggle");
    assert!(
        visual_cx.debug_bounds("composer-plan-reveal").is_some(),
        "PlanBar step list should remain mounted while its collapse transition plays"
    );
    visual_cx
        .background_executor
        .advance_clock(CollapsibleMotion::EXIT_DURATION + Duration::from_millis(60));
    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("composer-plan-steps").is_none());

    // Scrolling back to the inline PlanCard must undock PlanBar.
    let active_chat = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat")
    });

    active_chat.update(visual_cx, |chat, cx| {
        chat.scroll_to_top(cx);
    });
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("inline-plan-card").is_some(),
        "inline PlanCard must reappear when scrolled back to top"
    );
    assert!(
        visual_cx.debug_bounds("composer-plan-bar").is_none(),
        "sticky PlanBar must hide again once inline PlanCard is back in view"
    );
    assert!(visual_cx.debug_bounds("url-prompt-card").is_none());

    // Finish the turn: live inline PlanCard collapses into the Worked for inline plan chip.
    let _ = finish_tx.send(());

    wait_until(visual_cx, 100, 15, |visual_cx| {
        view.read_with(visual_cx, |v, cx| {
            v.workspace_view()
                .read(cx)
                .active_chat_view()
                .is_some_and(|chat| chat.read(cx).slots().phase == ChatPhase::Ready)
        })
    })
    .await;

    active_chat.update(visual_cx, |chat, cx| {
        chat.scroll_to_top(cx);
    });
    visual_cx.run_until_parked();
    assert!(
        visual_cx.debug_bounds("inline-plan-card").is_none(),
        "inline PlanCard must collapse once the turn settles"
    );
    assert!(
        visual_cx.debug_bounds("composer-plan-bar").is_none(),
        "sticky PlanBar must stay hidden once the turn settles"
    );

    let work_key = active_chat.read_with(visual_cx, |chat, _| {
        chat.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::WorkGroup(wg) if !wg.plan_steps.is_empty() => Some(wg.key.clone()),
                _ => None,
            })
            .expect("settled WorkGroup must carry turn plan_steps")
    });

    let chip_selector: &'static str = Box::leak(format!("plan-chip:{work_key}").into_boxed_str());
    let work_header_selector: &'static str =
        Box::leak(format!("work-group-header:{work_key}").into_boxed_str());
    let chip_reveal_selector: &'static str =
        Box::leak(format!("plan-chip-reveal:{work_key}").into_boxed_str());
    let chip_bounds = visual_cx
        .debug_bounds(chip_selector)
        .expect("Worked for inline plan chip must render");
    let header_bounds = visual_cx
        .debug_bounds(work_header_selector)
        .expect("Worked for header must render");

    assert!(
        (f32::from(chip_bounds.center().y) - f32::from(header_bounds.center().y)).abs() <= 4.0,
        "plan chip ({chip_bounds:?}) must sit inline on the same row as Worked for ({header_bounds:?})"
    );
    assert!(
        visual_cx.debug_bounds(chip_reveal_selector).is_none(),
        "plan chip checklist must stay collapsed until clicked"
    );

    visual_cx.simulate_click(chip_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    assert!(
        visual_cx.debug_bounds(chip_reveal_selector).is_some(),
        "clicking the Worked for plan chip must reveal the checklist below it"
    );
}

#[gpui::test]
async fn auth_required_card_copy_command_settings_deep_link_and_reconnect(cx: &mut TestAppContext) {
    struct AuthRecoveryClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        fail_prompt: Arc<AtomicBool>,
    }

    impl TestAgentClient for AuthRecoveryClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let events_tx = self.events_tx.clone();
            let should_fail = self.fail_prompt.load(Ordering::SeqCst);

            Box::pin(async move {
                if should_fail {
                    let message = "401 unauthorized: please run claude auth login";

                    // Simulate a CLI emitting the error text as an assistant delta right before
                    // returning the turn error so we verify deduplication into a single Notice.
                    let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                        delta: message.to_string(),
                    });
                    return Err(ChatError::auth_required(message));
                }

                let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                    delta: format!("Authenticated reply: {}", submission.text),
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
    let spawn_count = Arc::new(AtomicUsize::new(0));
    let fail_prompt = Arc::new(AtomicBool::new(true));
    let spawn_count_for_factory = Arc::clone(&spawn_count);
    let fail_prompt_for_factory = Arc::clone(&fail_prompt);

    let factory = simple_client_factory(move |events_tx| {
        spawn_count_for_factory.fetch_add(1, Ordering::SeqCst);
        AuthRecoveryClient {
            events_tx,
            fail_prompt: Arc::clone(&fail_prompt_for_factory),
        }
    });
    let bridge = AppRuntime::open_in_memory_with_factory(data_dir.path(), Some(factory))
        .expect("in-memory bridge");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            ws_dir.path().to_string_lossy().to_string(),
            Some("Auth Lab".to_string()),
            cx,
        )
        .expect("add workspace")
    });

    let claude_id = ProviderId::from("claude");

    let chat = store.update(visual_cx, |s, cx| {
        s.create_chat(
            Some(ws.id.clone()),
            Some(claude_id.clone()),
            Some("Claude Auth".to_string()),
            cx,
        )
        .expect("create claude chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, composer) = view.read_with(visual_cx, |v, cx| {
        let ws_view = v.workspace_view().read(cx);
        (
            ws_view.active_chat_view().expect("active chat view"),
            ws_view.composer_view().clone(),
        )
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Say hello", window, cx);
        composer.submit_current(window, cx);
    });
    wait_until(visual_cx, 120, 15, |visual_cx| {
        visual_cx.debug_bounds("auth-required-card").is_some()
    })
    .await;

    assert!(
        visual_cx.debug_bounds("auth-required-card").is_some(),
        "AuthRequired card must render above the composer"
    );
    assert!(
        visual_cx
            .debug_bounds("auth-required-error-detail")
            .is_some(),
        "AuthRequired card must display the error detail once inside the card"
    );
    assert!(
        visual_cx
            .debug_bounds("composer-last-error-banner")
            .is_none(),
        "duplicate generic red error bar must stay hidden while AuthRequired card is visible"
    );

    let (assistant_count, notices) = chat_view.read_with(visual_cx, |pane, _| {
        let assistant_count = pane
            .rows()
            .iter()
            .filter(|row| matches!(row.as_ref(), PreparedRow::AssistantMarkdown(_)))
            .count();

        let notices: Vec<String> = pane
            .rows()
            .iter()
            .filter_map(|row| match row.as_ref() {
                PreparedRow::Notice(notice) => Some(notice.message.to_string()),
                _ => None,
            })
            .collect();

        (assistant_count, notices)
    });

    assert_eq!(
        assistant_count, 0,
        "duplicate black assistant text matching the auth error must be removed"
    );
    assert!(
        notices.is_empty(),
        "AuthRequired error must not emit a duplicate red notice row above the auth card"
    );

    let phase = store.read_with(visual_cx, |s, _| {
        s.chats()
            .iter()
            .find(|entry| entry.chat_id == chat.chat_id)
            .map(|entry| entry.phase)
    });
    assert_eq!(phase, Some(ChatPhase::AuthRequired));

    // 1. Copy login command -> clipboard holds `claude auth login`.
    click_debug(visual_cx, "auth-copy-command-btn");
    let copied = visual_cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("copied login command");
    assert_eq!(copied, "claude auth login");

    // 2. Open Provider Settings -> Settings opens on Providers with Claude selected.
    click_debug(visual_cx, "auth-open-settings-btn");

    let (settings_open, dialog) = view.read_with(visual_cx, |v, cx| {
        (
            v.overlays().read(cx).is_settings_open(),
            v.settings_dialog().clone(),
        )
    });
    let is_providers_tab =
        dialog.read_with(visual_cx, |d, _| d.section() == SettingsSection::Providers);
    let providers_panel = dialog.update(visual_cx, |d, cx| d.providers_panel_for_test(cx));
    let selected_provider =
        providers_panel.read_with(visual_cx, |p, _| p.selected_provider_id_for_test());

    assert!(settings_open, "Settings dialog must open");
    assert!(
        is_providers_tab,
        "Settings dialog must navigate straight to the Providers tab"
    );
    assert_eq!(selected_provider, Some(claude_id));

    // Close settings, resolve credentials, then click Reconnect.
    let overlays = view.read_with(visual_cx, |v, _| v.overlays().clone());
    overlays.update(visual_cx, |ov, cx| ov.dismiss_dialogs(cx));
    visual_cx
        .background_executor
        .timer(Duration::from_millis(250))
        .await;
    visual_cx.run_until_parked();

    fail_prompt.store(false, Ordering::SeqCst);
    assert_eq!(spawn_count.load(Ordering::SeqCst), 1);
    click_debug_no_park(visual_cx, "auth-reconnect-btn");

    for _ in 0..120 {
        visual_cx.run_until_parked();

        let current_phase = store.read_with(visual_cx, |s, _| {
            s.chats()
                .iter()
                .find(|entry| entry.chat_id == chat.chat_id)
                .map(|entry| entry.phase)
        });

        if current_phase == Some(ChatPhase::Ready)
            && visual_cx.debug_bounds("auth-required-card").is_none()
        {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert_eq!(
        spawn_count.load(Ordering::SeqCst),
        2,
        "Reconnect must spawn a fresh client process so updated credentials take effect"
    );
    assert!(
        visual_cx.debug_bounds("auth-required-card").is_none(),
        "AuthRequired card must disappear after successful reconnect"
    );

    let recovered_phase = store.read_with(visual_cx, |s, _| {
        s.chats()
            .iter()
            .find(|entry| entry.chat_id == chat.chat_id)
            .map(|entry| entry.phase)
    });
    assert_eq!(recovered_phase, Some(ChatPhase::Ready));
}

#[gpui::test]
async fn auth_required_during_startup_resume_shows_card_and_retries_prompt(
    cx: &mut TestAppContext,
) {
    struct StartupAuthClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        fail_initialize: Arc<AtomicBool>,
    }

    impl TestAgentClient for StartupAuthClient {
        fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>> {
            let should_fail = self.fail_initialize.load(Ordering::SeqCst);

            Box::pin(async move {
                if should_fail {
                    return Err(ChatError::auth_required(
                        "Missing OPENAI_API_KEY; run codex login",
                    ));
                }

                Ok(InitializeOutcome {
                    capabilities: ClientCapabilities::default(),
                    agent_name: Some("Codex Test".to_string()),
                    agent_version: Some("1.0".to_string()),
                })
            })
        }

        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let events_tx = self.events_tx.clone();

            Box::pin(async move {
                let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                    delta: format!("Recovered answer: {}", submission.text),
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
    let spawn_count = Arc::new(AtomicUsize::new(0));
    let fail_initialize = Arc::new(AtomicBool::new(true));
    let spawn_count_for_factory = Arc::clone(&spawn_count);
    let fail_initialize_for_factory = Arc::clone(&fail_initialize);

    let factory = simple_client_factory(move |events_tx| {
        spawn_count_for_factory.fetch_add(1, Ordering::SeqCst);
        StartupAuthClient {
            events_tx,
            fail_initialize: Arc::clone(&fail_initialize_for_factory),
        }
    });
    let bridge = AppRuntime::open_in_memory_with_factory(data_dir.path(), Some(factory))
        .expect("in-memory bridge");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            ws_dir.path().to_string_lossy().to_string(),
            Some("Codex Lab".to_string()),
            cx,
        )
        .expect("add workspace")
    });

    let chat = store.update(visual_cx, |s, cx| {
        s.create_chat(
            Some(ws.id.clone()),
            Some(ProviderId::from("codex")),
            Some("Codex Startup Auth".to_string()),
            cx,
        )
        .expect("create codex chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, composer) = view.read_with(visual_cx, |v, cx| {
        let ws_view = v.workspace_view().read(cx);
        (
            ws_view.active_chat_view().expect("active chat view"),
            ws_view.composer_view().clone(),
        )
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Check auth recovery", window, cx);
        composer.submit_current(window, cx);
    });
    wait_until(visual_cx, 120, 15, |visual_cx| {
        visual_cx.debug_bounds("auth-required-card").is_some()
    })
    .await;

    assert!(
        visual_cx.debug_bounds("auth-required-card").is_some(),
        "startup AuthRequired failure must show the AuthRequired recovery card"
    );
    assert!(
        visual_cx
            .debug_bounds("auth-required-error-detail")
            .is_some(),
        "startup AuthRequired failure has no transcript notice, so the card shows the detail once"
    );

    let toasts_empty = view.read_with(visual_cx, |v, cx| {
        v.overlays().read(cx).toasts.read(cx).is_empty()
    });
    assert!(
        toasts_empty,
        "AuthRequired card must not also pop a bottom-right toast"
    );

    let phase = store.read_with(visual_cx, |s, _| {
        s.chats()
            .iter()
            .find(|entry| entry.chat_id == chat.chat_id)
            .map(|entry| entry.phase)
    });

    assert_eq!(
        phase,
        Some(ChatPhase::AuthRequired),
        "startup AuthRequired error must stay AuthRequired instead of degrading to Error"
    );

    // Fix credentials and click Reconnect & Retry.
    fail_initialize.store(false, Ordering::SeqCst);
    click_debug_no_park(visual_cx, "auth-reconnect-btn");

    for _ in 0..120 {
        visual_cx.run_until_parked();

        let footers = chat_view.read_with(visual_cx, |pane, _| {
            pane.rows()
                .iter()
                .filter(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
                .count()
        });

        if footers >= 1 {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(
        spawn_count.load(Ordering::SeqCst) >= 2,
        "Reconnect & Retry must spawn a fresh authenticated client"
    );
    assert!(
        visual_cx.debug_bounds("auth-required-card").is_none(),
        "AuthRequired card must disappear after successful retry"
    );

    let assistant_reply = chat_view.read_with(visual_cx, |pane, _| {
        pane.rows().iter().find_map(|row| match row.as_ref() {
            PreparedRow::AssistantMarkdown(assistant) => {
                assistant.preview_text.as_ref().map(ToString::to_string)
            }
            _ => None,
        })
    });

    assert_eq!(
        assistant_reply.as_deref(),
        Some("Recovered answer: Check auth recovery")
    );
}

#[derive(Default)]
struct MultiStepCardOutcomes {
    question: Option<QuestionDecision>,
    permissions: Vec<(String, PermissionDecision)>,
    urls: Vec<(String, UrlDecision)>,
}

struct MockWizardAndStackClient {
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    outcomes: Arc<Mutex<MultiStepCardOutcomes>>,
}

impl TestAgentClient for MockWizardAndStackClient {
    fn send_prompt(
        &self,
        _external_chat_id: ExternalChatId,
        _submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
        let tx = self.events_tx.clone();
        let outcomes = Arc::clone(&self.outcomes);

        Box::pin(async move {
            // 1. Multi-step QuestionPrompt covering single-select, boolean, optional integer, and multi-select.
            let (q_tx, q_rx) = oneshot::channel();

            let _ = tx.send(ClientEvent::QuestionRequested {
                prompt: QuestionPrompt {
                    question_request_id: "q-wizard-1".to_string(),
                    source: QuestionPromptSource::ElicitationForm,
                    delivery_mode: Default::default(),
                    source_message_id: None,
                    tool_call_id: None,
                    message: Some("Configure release options".to_string()),
                    questions: vec![
                        QuestionField {
                            id: "env".to_string(),
                            header: Some("Target".to_string()),
                            prompt: "Deploy to **staging** or `prod`?".to_string(),
                            input_type: QuestionFieldType::SingleSelect,
                            options: vec![
                                QuestionOption {
                                    id: "staging".to_string(),
                                    label: "Staging".to_string(),
                                    description: Some("Preview cluster".to_string()),
                                    recommended: Some(true),
                                },
                                QuestionOption {
                                    id: "prod".to_string(),
                                    label: "Production".to_string(),
                                    description: None,
                                    recommended: None,
                                },
                            ],
                            required: true,
                            allow_other: true,
                            other_field_id: None,
                            other_placeholder: None,
                            default_value: None,
                            min_length: None,
                            min_items: None,
                            max_items: None,
                        },
                        QuestionField {
                            id: "confirm".to_string(),
                            header: Some("Confirm".to_string()),
                            prompt: "Run smoke checks after rollout?".to_string(),
                            input_type: QuestionFieldType::Boolean,
                            options: Vec::new(),
                            required: true,
                            allow_other: false,
                            other_field_id: None,
                            other_placeholder: None,
                            default_value: None,
                            min_length: None,
                            min_items: None,
                            max_items: None,
                        },
                        QuestionField {
                            id: "retries".to_string(),
                            header: Some("Retries".to_string()),
                            prompt: "Optional retry count".to_string(),
                            input_type: QuestionFieldType::Integer,
                            options: Vec::new(),
                            required: false,
                            allow_other: false,
                            other_field_id: None,
                            other_placeholder: None,
                            default_value: None,
                            min_length: None,
                            min_items: None,
                            max_items: None,
                        },
                        QuestionField {
                            id: "checks".to_string(),
                            header: Some("Checks".to_string()),
                            prompt: "Pick exactly two verification steps".to_string(),
                            input_type: QuestionFieldType::MultiSelect,
                            options: vec![
                                QuestionOption {
                                    id: "lint".to_string(),
                                    label: "Lint".to_string(),
                                    description: None,
                                    recommended: None,
                                },
                                QuestionOption {
                                    id: "test".to_string(),
                                    label: "Unit tests".to_string(),
                                    description: None,
                                    recommended: None,
                                },
                                QuestionOption {
                                    id: "bench".to_string(),
                                    label: "Benchmarks".to_string(),
                                    description: None,
                                    recommended: None,
                                },
                            ],
                            required: true,
                            allow_other: false,
                            other_field_id: None,
                            other_placeholder: None,
                            default_value: None,
                            min_length: None,
                            min_items: Some(2),
                            max_items: Some(2),
                        },
                    ],
                    subagent_id: None,
                    subagent_label: Some("deployer".to_string()),
                },
                responder: q_tx,
            });

            let q_decision = q_rx.await.unwrap_or(QuestionDecision::Cancelled);
            outcomes.lock().question = Some(q_decision);

            // 2. Concurrent stacked PermissionPrompts (one normal + one is_question) and UrlPrompts.
            let (p1_tx, p1_rx) = oneshot::channel();
            let (p2_tx, p2_rx) = oneshot::channel();
            let (u1_tx, u1_rx) = oneshot::channel();
            let (u2_tx, u2_rx) = oneshot::channel();

            let _ = tx.send(ClientEvent::PermissionRequested {
                prompt: PermissionPrompt {
                    permission_request_id: "perm-stack-1".to_string(),
                    tool_call_id: ToolCallId::from("tc-stack-1"),
                    title: "Run cargo test".to_string(),
                    tool_type: ToolCallType::Execute,
                    is_question: false,
                    raw_input_preview: Some("cargo test".to_string()),
                    options: vec![PermissionOption {
                        option_id: "allow_a".to_string(),
                        name: "Allow A".to_string(),
                        option_type: PermissionOptionType::AllowOnce,
                        warning: Some("Runs local build scripts".to_string()),
                    }],
                    subagent_id: None,
                    subagent_label: None,
                    mcp_target: None,
                },
                responder: p1_tx,
            });

            let _ = tx.send(ClientEvent::PermissionRequested {
                prompt: PermissionPrompt {
                    permission_request_id: "perm-stack-2".to_string(),
                    tool_call_id: ToolCallId::from("tc-stack-2"),
                    title: "Proceed with cleanup?".to_string(),
                    tool_type: ToolCallType::Other,
                    is_question: true,
                    raw_input_preview: None,
                    options: vec![PermissionOption {
                        option_id: "allow_b".to_string(),
                        name: "Proceed".to_string(),
                        option_type: PermissionOptionType::AllowOnce,
                        warning: None,
                    }],
                    subagent_id: None,
                    subagent_label: Some("worker".to_string()),
                    mcp_target: None,
                },
                responder: p2_tx,
            });

            let _ = tx.send(ClientEvent::UrlRequested {
                prompt: UrlPrompt {
                    elicitation_request_id: "url-stack-1".to_string(),
                    elicitation_id: "elicit-stack-1".to_string(),
                    tool_call_id: None,
                    message: "Sign in to GitHub".to_string(),
                    url: "https://github.com/login".to_string(),
                    display_host: "github.com".to_string(),
                    subagent_id: None,
                    subagent_label: None,
                },
                responder: u1_tx,
            });

            let _ = tx.send(ClientEvent::UrlRequested {
                prompt: UrlPrompt {
                    elicitation_request_id: "url-stack-2".to_string(),
                    elicitation_id: "elicit-stack-2".to_string(),
                    tool_call_id: None,
                    message: "Sign in to Linear".to_string(),
                    url: "https://linear.app/login".to_string(),
                    display_host: "linear.app".to_string(),
                    subagent_id: None,
                    subagent_label: None,
                },
                responder: u2_tx,
            });

            let p1 = p1_rx.await.unwrap_or(PermissionDecision::Cancelled);
            let p2 = p2_rx.await.unwrap_or(PermissionDecision::Cancelled);
            let u1 = u1_rx.await.unwrap_or(UrlDecision::Cancelled);
            let u2 = u2_rx.await.unwrap_or(UrlDecision::Cancelled);

            {
                let mut guard = outcomes.lock();
                guard.permissions.push(("perm-stack-1".to_string(), p1));
                guard.permissions.push(("perm-stack-2".to_string(), p2));
                guard.urls.push(("url-stack-1".to_string(), u1));
                guard.urls.push(("url-stack-2".to_string(), u2));
            }

            let _ = tx.send(ClientEvent::AssistantTextDelta {
                delta: "Wizard and stacked cards completed.".to_string(),
            });

            Ok(PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            })
        })
    }
}

#[gpui::test]
async fn question_wizard_shortcuts_collapse_validation_and_stacked_cards(cx: &mut TestAppContext) {
    init_test_app(cx);
    let dir = TempDir::new().expect("temp dir");
    let outcomes = Arc::new(Mutex::new(MultiStepCardOutcomes::default()));
    let outcomes_for_factory = Arc::clone(&outcomes);

    let bridge = AppRuntime::open_in_memory_with_factory(
        dir.path(),
        Some(simple_client_factory(move |events_tx| {
            MockWizardAndStackClient {
                events_tx,
                outcomes: Arc::clone(&outcomes_for_factory),
            }
        })),
    )
    .expect("open wizard runtime");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                dir.path().to_string_lossy().to_string(),
                Some("Wizard".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Wizard Chat".to_string()),
                cx,
            )
            .expect("create chat");
    });

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Run wizard", window, cx);
        composer.submit_current(window, cx);
    });
    wait_until(visual_cx, 100, 15, |visual_cx| {
        visual_cx.debug_bounds("question-prompt-card").is_some()
    })
    .await;

    // Step 1/4: only step 1 options and step counter are rendered.
    assert!(visual_cx.debug_bounds("question-step-counter").is_some());
    assert!(visual_cx.debug_bounds("question-opt:env:prod").is_some());
    assert!(visual_cx.debug_bounds("question-other-box").is_some());
    assert!(
        visual_cx
            .debug_bounds("question-opt:confirm:true")
            .is_none()
    );

    let expanded_height = composer.read_with(visual_cx, |c, cx| c.desired_height(cx));

    // Esc collapses the card with a spring transition and unmounts the body once settled.
    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("question-card-collapsed").is_some());
    assert!(visual_cx.debug_bounds("question-prompt-card").is_none());
    assert!(
        visual_cx.debug_bounds("question-body-reveal").is_some(),
        "question body should stay mounted while its collapse transition plays"
    );

    visual_cx
        .background_executor
        .advance_clock(CollapsibleMotion::EXIT_DURATION + Duration::from_millis(60));
    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    assert!(
        visual_cx.debug_bounds("question-body-reveal").is_none(),
        "question body must unmount once collapse transition finishes"
    );
    let collapsed_height = composer.read_with(visual_cx, |c, cx| c.desired_height(cx));
    assert!(collapsed_height < expanded_height);

    // Click collapsed bar to expand back with spring reveal.
    let collapsed_bar = visual_cx
        .debug_bounds("question-card-collapsed")
        .expect("collapsed bar bounds");
    visual_cx.simulate_click(
        point(collapsed_bar.origin.x + px(40.0), collapsed_bar.center().y),
        Modifiers::none(),
    );
    visual_cx.run_until_parked();

    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));
        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
        visual_cx.run_until_parked();
    }

    assert!(visual_cx.debug_bounds("question-prompt-card").is_some());
    assert!(visual_cx.debug_bounds("question-form-body").is_some());

    // Clicking anywhere on the expanded title header collapses it again, and mid-flight click expands back.
    let expanded_header = visual_cx
        .debug_bounds("question-header-toggle")
        .expect("expanded question header toggle bounds");

    visual_cx.simulate_click(
        point(
            expanded_header.origin.x + px(28.0),
            expanded_header.center().y,
        ),
        Modifiers::none(),
    );

    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("question-card-collapsed").is_some());
    click_debug(visual_cx, "question-header-toggle");

    for _ in 0..6 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));
        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
        visual_cx.run_until_parked();
    }

    assert!(visual_cx.debug_bounds("question-prompt-card").is_some());

    // Step 1: press "2" to pick Production and auto-advance to step 2 (Boolean).
    visual_cx.simulate_keystrokes("2");
    visual_cx.run_until_parked();
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(220));
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("question-opt:confirm:true")
            .is_some(),
        "picking single-select option via digit key must auto-advance to step 2 Boolean choices"
    );

    // Step 2: press "1" to pick Yes (true) and auto-advance to step 3 (Optional Integer).
    visual_cx.simulate_keystrokes("1");
    visual_cx.run_until_parked();
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(220));
    visual_cx.run_until_parked();
    assert!(
        visual_cx.debug_bounds("question-skip-btn").is_some(),
        "optional unanswered step 3 must expose Skip button"
    );

    // Step 3: typing a non-integer shows inline validation error; clearing restores Skip.
    visual_cx.simulate_input("3.5");
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("question-validation-error")
            .is_some(),
        "non-integer input must show inline validation error"
    );

    visual_cx.simulate_keystrokes("backspace backspace backspace");
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("question-validation-error")
            .is_none()
    );

    // Skip step 3 -> step 4 (MultiSelect min 2, max 2), test Back and forward again.
    click_debug(visual_cx, "question-skip-btn");
    assert!(visual_cx.debug_bounds("question-opt:checks:lint").is_some());
    click_debug(visual_cx, "question-back-btn");
    assert!(visual_cx.debug_bounds("question-skip-btn").is_some());
    click_debug(visual_cx, "question-skip-btn");

    // Step 4: test min_items (1 selected -> error), valid (2 selected), max_items (3 selected -> error), then submit via Enter.
    visual_cx.simulate_keystrokes("1");
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("question-validation-error")
            .is_some()
    );

    visual_cx.simulate_keystrokes("2");
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("question-validation-error")
            .is_none()
    );

    visual_cx.simulate_keystrokes("3");
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("question-validation-error")
            .is_some()
    );

    visual_cx.simulate_keystrokes("3");
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("question-validation-error")
            .is_none()
    );

    visual_cx.simulate_keystrokes("enter");

    // Wait for stacked Permission + URL cards to appear together.
    wait_until(visual_cx, 100, 15, |visual_cx| {
        visual_cx
            .debug_bounds("permission-card:perm-stack-1")
            .is_some()
            && visual_cx
                .debug_bounds("permission-card:perm-stack-2")
                .is_some()
            && visual_cx.debug_bounds("url-cancel:url-stack-1").is_some()
            && visual_cx.debug_bounds("url-decline:url-stack-2").is_some()
    })
    .await;

    let mut expected = BTreeMap::new();
    expected.insert("env".to_string(), Value::String("prod".to_string()));
    expected.insert("confirm".to_string(), Value::Bool(true));

    expected.insert(
        "checks".to_string(),
        Value::Array(vec![
            Value::String("lint".to_string()),
            Value::String("test".to_string()),
        ]),
    );

    assert_eq!(
        outcomes.lock().question,
        Some(QuestionDecision::Accepted { answers: expected })
    );

    // Verify all 4 concurrent cards are mounted inside prompt-cards-stack simultaneously.
    assert!(visual_cx.debug_bounds("prompt-cards-stack").is_some());
    assert!(
        visual_cx
            .debug_bounds("permission-card:perm-stack-1")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("permission-card:perm-stack-2")
            .is_some()
    );
    assert!(visual_cx.debug_bounds("url-cancel:url-stack-1").is_some());
    assert!(visual_cx.debug_bounds("url-decline:url-stack-2").is_some());

    // Cancel permission 1 via X button; approve permission 2 via Proceed button.
    click_debug(visual_cx, "permission-cancel:perm-stack-1");

    click_debug(visual_cx, "permission-opt:allow_b");

    // Cancel URL 1 via X button (Cancelled), decline URL 2 via Decline button (Declined).
    wait_until(visual_cx, 40, 10, |visual_cx| {
        visual_cx.debug_bounds("url-cancel:url-stack-1").is_some()
    })
    .await;
    click_debug(visual_cx, "url-cancel:url-stack-1");

    click_debug_no_park(visual_cx, "url-decline:url-stack-2");
    wait_until(visual_cx, 100, 15, |_visual_cx| {
        outcomes.lock().urls.len() == 2
    })
    .await;
    let final_outcomes = outcomes.lock();

    assert_eq!(
        final_outcomes.permissions,
        vec![
            ("perm-stack-1".to_string(), PermissionDecision::Cancelled),
            (
                "perm-stack-2".to_string(),
                PermissionDecision::Selected {
                    option_id: "allow_b".to_string(),
                },
            ),
        ]
    );
    assert_eq!(
        final_outcomes.urls,
        vec![
            ("url-stack-1".to_string(), UrlDecision::Cancelled),
            ("url-stack-2".to_string(), UrlDecision::Declined),
        ]
    );
}

#[gpui::test]
async fn question_card_wraps_long_text_and_folds_optional_freeform_inline(cx: &mut TestAppContext) {
    use nmd_chat_core::fold_optional_freeform_fields;

    struct LongQuestionClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        answer_out: Arc<Mutex<Option<QuestionDecision>>>,
    }

    impl TestAgentClient for LongQuestionClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let tx = self.events_tx.clone();
            let answer_out = Arc::clone(&self.answer_out);

            Box::pin(async move {
                let q1_text = "新增的「Chat transcript 字体大小」希望覆盖对话中的哪些区域？（目前用户气泡与助手 Markdown 正文已由「Chat font size」控制，默认 14px，为了测试超长标题在卡片头部是否会自动换行而不会覆盖右侧进度提示或超出卡片边界，这里额外补充一段较长的说明文本）";
                let q2_text = "过程记录中不同层级文字应如何跟随该字号变化？";

                let raw_fields = vec![
                    QuestionField {
                        id: "q1".to_string(),
                        header: Some(q1_text.to_string()),
                        prompt: q1_text.to_string(),
                        input_type: QuestionFieldType::SingleSelect,
                        options: vec![
                            QuestionOption {
                                id: "all".to_string(),
                                label: "(Recommended) 对话流中的所有过程/工具记录（思考过程、工具调用步骤与输入输出、任务清单、后台任务、子代理、产物与 Diff 摘要等，这是一段专门用来验证超长单选选项文本能够在不超出右侧快捷键角标和卡片边框的情况下自动换行的测试文案）".to_string(),
                                description: None,
                                recommended: Some(true),
                            },
                            QuestionOption {
                                id: "workgroup".to_string(),
                                label: "仅 WorkGroup（思考过程文本、Worked for 标题、工具调用行及输入输出框）".to_string(),
                                description: None,
                                recommended: None,
                            },
                        ],
                        required: false,
                        allow_other: false,
                        other_field_id: None,
                        other_placeholder: None,
                        default_value: None,
                        min_length: None,
                        min_items: None,
                        max_items: None,
                    },
                    QuestionField {
                        id: "q1_freeform".to_string(),
                        header: None,
                        prompt: format!("Optional free-form answer to: {q1_text}"),
                        input_type: QuestionFieldType::Text,
                        options: Vec::new(),
                        required: false,
                        allow_other: false,
                        other_field_id: None,
                        other_placeholder: None,
                        default_value: None,
                        min_length: None,
                        min_items: None,
                        max_items: None,
                    },
                    QuestionField {
                        id: "q2".to_string(),
                        header: Some(q2_text.to_string()),
                        prompt: q2_text.to_string(),
                        input_type: QuestionFieldType::SingleSelect,
                        options: vec![QuestionOption {
                            id: "scale".to_string(),
                            label: "按固定差值联动缩放".to_string(),
                            description: None,
                            recommended: Some(true),
                        }],
                        required: false,
                        allow_other: false,
                        other_field_id: None,
                        other_placeholder: None,
                        default_value: None,
                        min_length: None,
                        min_items: None,
                        max_items: None,
                    },
                    QuestionField {
                        id: "q2_freeform".to_string(),
                        header: None,
                        prompt: format!("Optional free-form answer to: {q2_text}"),
                        input_type: QuestionFieldType::Text,
                        options: Vec::new(),
                        required: false,
                        allow_other: false,
                        other_field_id: None,
                        other_placeholder: None,
                        default_value: None,
                        min_length: None,
                        min_items: None,
                        max_items: None,
                    },
                ];
                let questions = fold_optional_freeform_fields(raw_fields);
                let (q_tx, q_rx) = oneshot::channel();

                let _ = tx.send(ClientEvent::QuestionRequested {
                    prompt: QuestionPrompt {
                        question_request_id: "q-wrap-fold-1".to_string(),
                        source: QuestionPromptSource::ElicitationForm,
                        delivery_mode: Default::default(),
                        source_message_id: None,
                        tool_call_id: None,
                        message: Some("The agent has 2 questions.".to_string()),
                        questions,
                        subagent_id: None,
                        subagent_label: None,
                    },
                    responder: q_tx,
                });

                let decision = q_rx.await.unwrap_or(QuestionDecision::Cancelled);
                *answer_out.lock() = Some(decision);

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }
    }

    init_test_app(cx);
    let dir = TempDir::new().expect("temp data dir");
    let answer_out: Arc<Mutex<Option<QuestionDecision>>> = Arc::new(Mutex::new(None));
    let answer_out_for_factory = Arc::clone(&answer_out);

    let bridge = AppRuntime::open_in_memory_with_factory(
        dir.path(),
        Some(simple_client_factory(move |events_tx| LongQuestionClient {
            events_tx,
            answer_out: Arc::clone(&answer_out_for_factory),
        })),
    )
    .expect("open in-memory bridge");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                dir.path().to_string_lossy().to_string(),
                Some("Repo".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    store.update(visual_cx, |store, cx| {
        store
            .create_chat(Some(ws.id.clone()), None, Some("Wrap Chat".to_string()), cx)
            .expect("create chat");
    });

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("ask me", window, cx);
        composer.submit_current(window, cx);
    });
    wait_until(visual_cx, 100, 15, |visual_cx| {
        visual_cx.debug_bounds("question-prompt-card").is_some()
    })
    .await;

    let card_bounds = visual_cx
        .debug_bounds("question-prompt-card")
        .expect("question card bounds");
    let header_title_bounds = visual_cx
        .debug_bounds("question-header-title")
        .expect("question header title bounds");
    let header_right_bounds = visual_cx
        .debug_bounds("question-header-right")
        .expect("question header right bounds");

    let opt_row_bounds = visual_cx
        .debug_bounds("question-opt:q1:all")
        .expect("option 1 row bounds");
    let opt_label_bounds = visual_cx
        .debug_bounds("question-opt-label:q1:all")
        .expect("option 1 label bounds");
    let opt_kbd_bounds = visual_cx
        .debug_bounds("question-opt-kbd:q1:all")
        .expect("option 1 kbd bounds");
    let other_box_bounds = visual_cx
        .debug_bounds("question-other-box")
        .expect("inline optional other box should render at bottom of choices");

    assert!(
        header_title_bounds.right() <= header_right_bounds.left() + px(1.0),
        "Header title must wrap and stay left of header_right (title={header_title_bounds:?}, right={header_right_bounds:?})"
    );
    assert!(
        header_title_bounds.right() <= card_bounds.right() + px(1.0),
        "Header title must not overflow the card right edge"
    );
    assert!(
        opt_label_bounds.right() <= opt_kbd_bounds.left() + px(1.0),
        "Option label must wrap and stay left of shortcut badge (label={opt_label_bounds:?}, kbd={opt_kbd_bounds:?})"
    );
    assert!(
        opt_label_bounds.right() <= opt_row_bounds.right() + px(1.0)
            && opt_row_bounds.right() <= card_bounds.right() + px(1.0),
        "Option label and row must stay within card bounds"
    );
    assert!(
        opt_row_bounds.size.height > px(42.0),
        "Long option label should wrap onto multiple lines instead of clipping (row={opt_row_bounds:?})"
    );
    assert!(
        other_box_bounds.top() > opt_row_bounds.bottom(),
        "Inline optional write-in option should appear below the choice options"
    );

    // Click the inline Optional option box, type a custom answer, and press Enter to advance to Q2 (not a separate Q1 freeform step!).
    visual_cx.simulate_click(other_box_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx.simulate_input("自定义范围");
    visual_cx.simulate_keystrokes("enter");
    visual_cx.run_until_parked();
    assert!(
        visual_cx.debug_bounds("question-opt:q2:scale").is_some(),
        "Confirming Q1 must advance directly to Q2 (2 total steps, not 4)"
    );

    // Pick Q2 option 1 via shortcut key -> auto-submits the 2-question form.
    visual_cx.simulate_keystrokes("1");
    visual_cx.run_until_parked();
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(240));
    visual_cx.run_until_parked();
    assert!(
        pump_until(visual_cx, |_| answer_out.lock().is_some()).await,
        "2-question form should submit after answering Q2"
    );

    let mut expected = BTreeMap::new();
    expected.insert(
        "q1_freeform".to_string(),
        Value::String("自定义范围".to_string()),
    );
    expected.insert("q2".to_string(), Value::String("scale".to_string()));
    assert_eq!(
        answer_out.lock().clone(),
        Some(QuestionDecision::Accepted { answers: expected })
    );
}

#[gpui::test]
async fn proceed_artifact_submits_prompt_without_reentrant_panic_or_clearing_draft(
    cx: &mut TestAppContext,
) {
    struct ProceedArtifactClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        sent_prompts: Arc<Mutex<Vec<String>>>,
    }

    impl TestAgentClient for ProceedArtifactClient {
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
                    delta: format!("Proceeding: {}", submission.text),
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
    let factory = simple_client_factory(move |events_tx| ProceedArtifactClient {
        events_tx,
        sent_prompts: Arc::clone(&sent_prompts_for_factory),
    });
    let bridge = AppRuntime::open_in_memory_with_factory(data_dir.path(), Some(factory))
        .expect("in-memory bridge");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            ws_dir.path().to_string_lossy().to_string(),
            Some("Artifact Lab".to_string()),
            cx,
        )
        .expect("add workspace")
    });

    let chat = store.update(visual_cx, |s, cx| {
        s.create_chat(
            Some(ws.id.clone()),
            Some(ProviderId::from("claude")),
            Some("Plan Chat".to_string()),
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

    composer.update_in(visual_cx, |c, window, cx| {
        c.set_draft_text("Unsent follow-up notes", window, cx);
    });
    visual_cx.run_until_parked();

    chat_view.update(visual_cx, |_pane, cx| {
        cx.emit(ChatViewEvent::ProceedArtifact {
            chat_id: chat.chat_id.clone(),
            artifact_id: gpui::SharedString::from("plan-1"),
            title: gpui::SharedString::from("implementation_plan.md"),
            path: None,
        });
    });

    assert!(
        pump_until(visual_cx, |_vcx| !sent_prompts.lock().is_empty()).await,
        "proceeding an artifact must submit the proceed prompt without panicking"
    );

    assert_eq!(
        sent_prompts.lock().as_slice(),
        &["Proceed with implementation_plan.md".to_string()]
    );
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "Unsent follow-up notes",
        "proceeding an artifact must preserve the user's unsent composer draft"
    );
}

#[gpui::test]
async fn async_and_optional_question_cards_lifecycle_and_focus(cx: &mut TestAppContext) {
    init_test_app(cx);

    use nmd_chat::agent_client::{
        AgentClient, BoxFuture, ChatSessionStart, ClientCapabilities, ClientEvent,
        InitializeOutcome, ListedExternalChat, PromptOutcome, PromptStopReason, PromptSubmission,
        QuestionDecision, SteerOutcome,
    };
    use nmd_protocol::chat::{
        QuestionField, QuestionFieldType, QuestionOption, QuestionPrompt,
        QuestionPromptDeliveryMode, QuestionPromptSource, SteeringMode,
    };
    use tokio::sync::Notify;
    use tokio::sync::mpsc::UnboundedSender;

    struct MockAsyncAndOptionalClient {
        events_tx: UnboundedSender<ClientEvent>,
        steered_texts: Arc<Mutex<Vec<String>>>,
        steer_notify: Arc<Notify>,
        optional_decision: Arc<Mutex<Option<QuestionDecision>>>,
    }

    impl AgentClient for MockAsyncAndOptionalClient {
        fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>> {
            Box::pin(async {
                Ok(InitializeOutcome {
                    agent_name: Some("MockCodex".to_string()),
                    agent_version: None,
                    capabilities: ClientCapabilities {
                        steering_mode: Some(SteeringMode::Extension),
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
            Box::pin(async {
                Ok(ChatSessionStart {
                    external_chat_id: ExternalChatId::from("ext-async-ui-1"),
                    config_options: Vec::new(),
                    commands: Vec::new(),
                })
            })
        }

        fn load_chat(
            &self,
            external_chat_id: ExternalChatId,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            Box::pin(async move {
                Ok(ChatSessionStart {
                    external_chat_id,
                    config_options: Vec::new(),
                    commands: Vec::new(),
                })
            })
        }

        fn resume_chat(
            &self,
            external_chat_id: ExternalChatId,
            cwd: String,
            additional_dirs: Vec<String>,
            mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            self.load_chat(external_chat_id, cwd, additional_dirs, mcp_servers)
        }

        fn fork_chat(
            &self,
            source_external_chat_id: ExternalChatId,
            cwd: String,
            additional_dirs: Vec<String>,
            mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            self.load_chat(source_external_chat_id, cwd, additional_dirs, mcp_servers)
        }

        fn list_chats(
            &self,
            _cwd: Option<String>,
        ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, ChatError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let tx = self.events_tx.clone();
            let steer_notify = Arc::clone(&self.steer_notify);
            let optional_decision = Arc::clone(&self.optional_decision);

            Box::pin(async move {
                let async_prompt = QuestionPrompt {
                    question_request_id: nmd_chat_core::async_question_request_id("async-ui-1"),
                    source: QuestionPromptSource::AsyncMessage,
                    delivery_mode: QuestionPromptDeliveryMode::Async,
                    source_message_id: Some("async-ui-1".to_string()),
                    tool_call_id: None,
                    message: None,
                    questions: vec![QuestionField {
                        id: "q_0".to_string(),
                        header: None,
                        prompt: "Which target cluster?".to_string(),
                        input_type: QuestionFieldType::SingleSelect,
                        options: vec![
                            QuestionOption {
                                id: "Staging".to_string(),
                                label: "Staging".to_string(),
                                description: None,
                                recommended: None,
                            },
                            QuestionOption {
                                id: "Prod".to_string(),
                                label: "Prod".to_string(),
                                description: None,
                                recommended: None,
                            },
                        ],
                        required: true,
                        allow_other: true,
                        other_field_id: None,
                        other_placeholder: None,
                        default_value: None,
                        min_length: None,
                        min_items: None,
                        max_items: None,
                    }],
                    subagent_id: None,
                    subagent_label: None,
                };

                let _ = tx.send(ClientEvent::AsyncQuestionMessage {
                    message_id: "async-ui-1".to_string(),
                    text: "Which target cluster?\n- Staging\n- Prod".to_string(),
                    prompt: async_prompt,
                });

                // Wait until the user answers the async question via steer_turn.
                steer_notify.notified().await;

                // Then issue an optional (`isBlocking: false`) question prompt.
                let (opt_tx, opt_rx) = oneshot::channel();

                let _ = tx.send(ClientEvent::QuestionRequested {
                    prompt: QuestionPrompt {
                        question_request_id: "opt-ui-1".to_string(),
                        source: QuestionPromptSource::ElicitationForm,
                        delivery_mode: QuestionPromptDeliveryMode::Optional,
                        source_message_id: None,
                        tool_call_id: None,
                        message: None,
                        questions: vec![QuestionField {
                            id: "fmt".to_string(),
                            header: Some("Format".to_string()),
                            prompt: "Run formatter?".to_string(),
                            input_type: QuestionFieldType::SingleSelect,
                            options: vec![QuestionOption {
                                id: "Yes".to_string(),
                                label: "Yes".to_string(),
                                description: None,
                                recommended: None,
                            }],
                            required: true,
                            allow_other: true,
                            other_field_id: None,
                            other_placeholder: None,
                            default_value: None,
                            min_length: None,
                            min_items: None,
                            max_items: None,
                        }],
                        subagent_id: None,
                        subagent_label: None,
                    },
                    responder: opt_tx,
                });

                *optional_decision.lock() =
                    Some(opt_rx.await.unwrap_or(QuestionDecision::Cancelled));

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }

        fn steer_turn(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<SteerOutcome, ChatError>> {
            let steered_texts = Arc::clone(&self.steered_texts);
            let steer_notify = Arc::clone(&self.steer_notify);

            Box::pin(async move {
                steered_texts.lock().push(submission.text);
                steer_notify.notify_one();
                Ok(SteerOutcome::Steered)
            })
        }

        fn cancel_turn(
            &self,
            _external_chat_id: ExternalChatId,
        ) -> BoxFuture<'_, Result<(), ChatError>> {
            Box::pin(async { Ok(()) })
        }

        fn set_mode(
            &self,
            _external_chat_id: ExternalChatId,
            _mode_id: String,
        ) -> BoxFuture<'_, Result<(), ChatError>> {
            Box::pin(async { Ok(()) })
        }

        fn set_config_option(
            &self,
            _external_chat_id: ExternalChatId,
            _config_id: String,
            _value: String,
        ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, ChatError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn close(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    let dir = TempDir::new().expect("temp dir");
    let steered_texts = Arc::new(Mutex::new(Vec::<String>::new()));
    let steer_notify = Arc::new(Notify::new());
    let optional_decision = Arc::new(Mutex::new(None::<QuestionDecision>));

    let steered_for_factory = Arc::clone(&steered_texts);
    let notify_for_factory = Arc::clone(&steer_notify);
    let opt_for_factory = Arc::clone(&optional_decision);

    let bridge = AppRuntime::open_in_memory_with_factory(
        dir.path(),
        Some(simple_client_factory(move |events_tx| {
            MockAsyncAndOptionalClient {
                events_tx,
                steered_texts: Arc::clone(&steered_for_factory),
                steer_notify: Arc::clone(&notify_for_factory),
                optional_decision: Arc::clone(&opt_for_factory),
            }
        })),
    )
    .expect("open runtime");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                dir.path().to_string_lossy().to_string(),
                Some("AsyncQ".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    store.update(visual_cx, |store, cx| {
        store
            .create_chat(Some(ws.id.clone()), None, Some("Async UI".to_string()), cx)
            .expect("create chat");
    });

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        let handle = composer.input_focus_handle(cx);
        window.focus(&handle, cx);
        composer.set_draft_text("Start async question flow", window, cx);
        composer.submit_current(window, cx);
        window.focus(&handle, cx);
    });

    // 1. Async question card arrives expanded by default with Async badge + "Answer later" button.
    wait_until(visual_cx, 100, 15, |visual_cx| {
        visual_cx.debug_bounds("question-prompt-card").is_some()
            && visual_cx.debug_bounds("question-async-badge").is_some()
            && visual_cx
                .debug_bounds("question-answer-later-btn")
                .is_some()
    })
    .await;

    let composer_still_focused =
        visual_cx.update(|window, cx| composer.read(cx).input_focus_handle(cx).is_focused(window));
    assert!(
        composer_still_focused,
        "async question arrival must expand without stealing focus from composer input"
    );

    // 2. Click "Answer later" -> floating card hides while transcript keeps the reopen button.
    click_debug_no_park(visual_cx, "question-answer-later-btn");

    wait_until(visual_cx, 100, 15, |visual_cx| {
        visual_cx.debug_bounds("question-prompt-card").is_none()
            && visual_cx
                .debug_bounds("reopen-async-question-btn:async-ui-1")
                .is_some()
    })
    .await;

    // 3. Click "Answer questions" on the transcript message -> card reopens!
    click_debug_no_park(visual_cx, "reopen-async-question-btn:async-ui-1");
    wait_until(visual_cx, 100, 15, |visual_cx| {
        visual_cx.debug_bounds("question-prompt-card").is_some()
    })
    .await;

    // 4. Select Staging & submit -> triggers steer_turn with reply block and hides reopen button.
    click_debug(visual_cx, "question-opt:q_0:Staging");
    click_debug_no_park(visual_cx, "question-submit-btn");

    // 5. Optional (`isBlocking: false`) question arrives next -> shows Optional badge & Skip button.
    wait_until(visual_cx, 100, 15, |visual_cx| {
        visual_cx.debug_bounds("question-optional-badge").is_some()
            && visual_cx
                .debug_bounds("question-skip-optional-btn")
                .is_some()
    })
    .await;

    {
        let steered = steered_texts.lock();
        assert_eq!(steered.len(), 1);
        let parsed = nmd_chat_core::parse_async_question_reply_message(&steered[0])
            .expect("steered async reply block");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].answer, "Staging");
    }

    assert!(
        visual_cx
            .debug_bounds("reopen-async-question-btn:async-ui-1")
            .is_none(),
        "reopen button must disappear once async question is answered"
    );

    // 6. Click Skip on Optional question -> delivers QuestionDecision::Declined.
    click_debug_no_park(visual_cx, "question-skip-optional-btn");
    wait_until(visual_cx, 100, 15, |_visual_cx| {
        optional_decision.lock().is_some()
    })
    .await;
    assert_eq!(*optional_decision.lock(), Some(QuestionDecision::Declined));
}
