use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui::{Modifiers, SharedString, TestAppContext, point, px};
use nmd_base::id::{ProviderId, ToolCallId};
use nmd_chat::agent_client::{
    ClientCapabilities, ClientEvent, InitializeOutcome, PermissionDecision, PromptOutcome,
    PromptStopReason, QuestionDecision, SteerOutcome, ToolCallNormalizedMeta, ToolCallUpdateData,
    TranscriptEvent, UrlDecision,
};
use nmd_chat::error::ChatError;
use nmd_chat::test_support::{ScriptedAgentClient, ScriptedAgentFactoryExt, TurnScript};
use nmd_chat_core::{
    async_question_request_id, fold_optional_freeform_fields, parse_async_question_reply_message,
};
use nmd_chat_ui::{ChatViewEvent, PreparedRow};
use nmd_protocol::chat::{
    ChatPhase, PermissionOption, PermissionOptionType, PlanStep, PlanStepStatus, QuestionFieldType,
    QuestionPromptDeliveryMode, QuestionPromptSource, SteeringMode, ToolCallStatus, ToolCallType,
};
use nmd_protocol::fixtures::{
    permission_prompt, question_field_multi, question_field_single, question_field_text,
    question_option, question_prompt, url_prompt,
};
use nmd_ui::CollapsibleMotion;
use parking_lot::Mutex;
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::{Notify, oneshot};

use super::super::settings_dialog::SettingsSection;
use super::super::test_support::{AppTestHarness, click_debug_no_park, pump_until, wait_until};

fn end_turn_ok() -> Result<PromptOutcome, ChatError> {
    Ok(PromptOutcome {
        stop_reason: PromptStopReason::EndTurn,
        usage: None,
    })
}

#[gpui::test]
async fn interactive_permission_question_url_cards_and_plan_bar_roundtrip(cx: &mut TestAppContext) {
    #[derive(Default)]
    struct Outcomes {
        permission: Option<PermissionDecision>,
        question: Option<QuestionDecision>,
        url: Option<UrlDecision>,
    }

    let outcomes = Arc::new(Mutex::new(Outcomes::default()));
    let (finish_tx, finish_rx) = oneshot::channel::<()>();
    let finish_signal = Arc::new(Mutex::new(Some(finish_rx)));
    let outcomes_turn = Arc::clone(&outcomes);

    let (factory, _handle) = ScriptedAgentClient::builder()
        .on_next_turn(TurnScript::custom(move |_sub, tx| {
            let outcomes = Arc::clone(&outcomes_turn);
            let finish_signal = Arc::clone(&finish_signal);

            async move {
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

                let _ = tx.send(ClientEvent::main_transcript(
                    TranscriptEvent::ToolCallStarted {
                        tool_call_id: ToolCallId::from("tc-perm-1"),
                        name: "run_command".to_string(),
                        title: "ls -la".to_string(),
                        tool_kind: ToolCallType::Execute,
                        status: ToolCallStatus::InProgress,
                        locations: Vec::new(),
                        input_text: None,
                        normalized: ToolCallNormalizedMeta::default(),
                    },
                ));

                // 1. Permission approval roundtrip.
                let (perm_tx, perm_rx) = oneshot::channel();

                let _ = tx.send(ClientEvent::PermissionRequested {
                    prompt: permission_prompt(
                        "perm-req-1",
                        "tc-perm-1",
                        "Run ls -la",
                        Some("ls -la"),
                    ),
                    responder: perm_tx,
                });

                outcomes.lock().permission =
                    Some(perm_rx.await.unwrap_or(PermissionDecision::Cancelled));

                // 2. Question form roundtrip.
                let (q_tx, q_rx) = oneshot::channel();
                let mut staging = question_option("staging", "Staging");
                staging.description = Some("Safe preview".to_string());
                staging.recommended = Some(true);

                let mut field = question_field_single(
                    "target",
                    "Select environment",
                    vec![staging, question_option("prod", "Production")],
                );
                field.header = Some("Target".to_string());

                let mut q_prompt = question_prompt(
                    "q-req-1",
                    QuestionPromptSource::ElicitationForm,
                    vec![field],
                );
                q_prompt.message = Some("Choose deployment target".to_string());
                let _ = tx.send(ClientEvent::QuestionRequested {
                    prompt: q_prompt,
                    responder: q_tx,
                });
                outcomes.lock().question = Some(q_rx.await.unwrap_or(QuestionDecision::Cancelled));

                // 3. URL elicitation roundtrip.
                let (url_tx, url_rx) = oneshot::channel();

                let _ = tx.send(ClientEvent::UrlRequested {
                    prompt: url_prompt(
                        "url-req-1",
                        "Authorize OAuth sign-in",
                        "https://example.com/oauth",
                        "example.com",
                    ),
                    responder: url_tx,
                });

                outcomes.lock().url = Some(url_rx.await.unwrap_or(UrlDecision::Cancelled));

                let _ = tx.send(ClientEvent::main_transcript(
                    TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
                        tool_call_id: ToolCallId::from("tc-perm-1"),
                        status: Some(ToolCallStatus::Completed),
                        output_text: Some("ok".to_string()),
                        exit_code: Some(0),
                        ..ToolCallUpdateData::default()
                    }),
                ));

                let long_reply: String = (0..50)
                    .map(|idx| {
                        format!(
                            "All interactive prompts handled: detailed summary paragraph {idx}.\n\n"
                        )
                    })
                    .collect();

                let _ = tx.send(ClientEvent::main_transcript(
                    TranscriptEvent::AssistantTextDelta(long_reply),
                ));

                let finish_rx = finish_signal.lock().take();

                if let Some(rx) = finish_rx {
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

                end_turn_ok()
            }
        }))
        .build_factory();

    let mut h = AppTestHarness::with_factory(factory, cx);
    h.wait_ready().await;
    let ws_path = h.temp_dir.path().to_path_buf();
    h.create_workspace_and_chat(&ws_path, Some("Interactive"), None, Some("Prompts"));
    h.submit_prompt("Run interactive flow");

    assert!(
        wait_until(h.visual_cx, 100, 15, |vcx| {
            vcx.debug_bounds("permission-prompt-card").is_some()
        })
        .await
    );

    let inline_card_bounds = h.bounds("inline-plan-card").expect("inline PlanCard");
    let inline_step0_bounds = h.bounds("inline-plan-step:0").expect("inline step 0");
    let inline_step1_bounds = h.bounds("inline-plan-step:1").expect("inline step 1");
    assert!(h.bounds("composer-plan-bar").is_none());

    let active_chat = h.active_chat_view();

    assert!(active_chat.read_with(h.visual_cx, |chat, _| {
        chat.rows()
            .iter()
            .any(|row| matches!(row.as_ref(), PreparedRow::WorkGroup(wg) if wg.waiting_approval))
    }));

    // Approve permission -> QuestionPrompt appears.
    click_debug_no_park(h.visual_cx, "permission-opt:allow_once");

    assert!(
        wait_until(h.visual_cx, 100, 15, |vcx| {
            vcx.debug_bounds("question-prompt-card").is_some()
        })
        .await
    );
    assert_eq!(
        outcomes.lock().permission,
        Some(PermissionDecision::Selected {
            option_id: "allow_once".to_string(),
        })
    );

    // Select Production -> UrlPrompt appears.
    h.click("question-opt:target:prod");
    click_debug_no_park(h.visual_cx, "question-submit-btn");

    assert!(
        wait_until(h.visual_cx, 100, 15, |vcx| {
            vcx.debug_bounds("url-prompt-card").is_some()
        })
        .await
    );

    let expected_answers =
        BTreeMap::from([("target".to_string(), Value::String("prod".to_string()))]);

    assert_eq!(
        outcomes.lock().question,
        Some(QuestionDecision::Accepted {
            answers: expected_answers,
        })
    );

    // Decline URL -> long reply docks PlanBar.
    click_debug_no_park(h.visual_cx, "url-decline-btn");

    assert!(
        wait_until(h.visual_cx, 100, 15, |vcx| {
            outcomes.lock().url.is_some() && vcx.debug_bounds("composer-plan-bar").is_some()
        })
        .await
    );
    assert_eq!(outcomes.lock().url, Some(UrlDecision::Declined));
    assert!(h.bounds("composer-plan-steps").is_none());

    // Toggle docked PlanBar open and check geometry alignment with inline PlanCard.
    h.click("composer-plan-toggle");
    h.advance_frames(8, 45);
    assert!(h.bounds("composer-plan-steps").is_some());

    let docked_bar = h.bounds("composer-plan-bar").expect("docked PlanBar");
    let docked_step0 = h.bounds("composer-plan-step:0").expect("docked step 0");
    let docked_step1 = h.bounds("composer-plan-step:1").expect("docked step 1");
    let inline_pitch = f32::from(inline_step1_bounds.origin.y - inline_step0_bounds.origin.y);
    let docked_pitch = f32::from(docked_step1.origin.y - docked_step0.origin.y);
    let inline_inset_x = f32::from(inline_step0_bounds.origin.x - inline_card_bounds.origin.x);
    let docked_inset_x = f32::from(docked_step0.origin.x - docked_bar.origin.x);

    assert!(
        (f32::from(docked_step0.size.height) - f32::from(inline_step0_bounds.size.height)).abs()
            <= 0.5
    );
    assert!((docked_pitch - inline_pitch).abs() <= 0.5);
    assert!((docked_inset_x - inline_inset_x).abs() <= 0.5);

    h.click("composer-plan-toggle");
    assert!(h.bounds("composer-plan-reveal").is_some());
    let exit_ms = CollapsibleMotion::EXIT_DURATION.as_millis() as u64 + 60;
    let _ = h.step_frame(exit_ms);
    assert!(h.bounds("composer-plan-steps").is_none());

    // Scrolling back to top undocks PlanBar.
    active_chat.update(h.visual_cx, |chat, cx| chat.scroll_to_top(cx));
    h.visual_cx.run_until_parked();
    assert!(h.bounds("inline-plan-card").is_some());
    assert!(h.bounds("composer-plan-bar").is_none());
    assert!(h.bounds("url-prompt-card").is_none());

    // Finish turn -> live PlanCard collapses into Worked-for inline plan chip.
    let _ = finish_tx.send(());

    assert!(
        wait_until(h.visual_cx, 100, 15, |vcx| {
            active_chat.read_with(vcx, |chat, _| chat.slots().phase == ChatPhase::Ready)
        })
        .await
    );

    active_chat.update(h.visual_cx, |chat, cx| chat.scroll_to_top(cx));
    h.visual_cx.run_until_parked();
    assert!(h.bounds("inline-plan-card").is_none());
    assert!(h.bounds("composer-plan-bar").is_none());

    let work_key = active_chat.read_with(h.visual_cx, |chat, _| {
        chat.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::WorkGroup(wg) if !wg.plan_steps.is_empty() => Some(wg.key.clone()),
                _ => None,
            })
            .expect("settled WorkGroup must include turn plan_steps")
    });

    let chip_sel = format!("plan-chip:{work_key}");
    let header_sel = format!("work-group-header:{work_key}");
    let reveal_sel = format!("plan-chip-reveal:{work_key}");
    let chip_bounds = h.bounds(&chip_sel).expect("plan chip");
    let header_bounds = h.bounds(&header_sel).expect("work header");
    assert!((f32::from(chip_bounds.center().y) - f32::from(header_bounds.center().y)).abs() <= 4.0);
    assert!(h.bounds(&reveal_sel).is_none());

    h.click(&chip_sel);
    assert!(h.bounds(&reveal_sel).is_some());
}

#[gpui::test]
async fn auth_required_card_copy_command_settings_deep_link_and_reconnect(cx: &mut TestAppContext) {
    let fail_prompt = Arc::new(AtomicBool::new(true));
    let fail_turn = Arc::clone(&fail_prompt);

    let (factory, handle) = ScriptedAgentClient::builder()
        .default_turn(move |sub| {
            let fail = Arc::clone(&fail_turn);

            TurnScript::custom(move |_, tx| {
                let fail = Arc::clone(&fail);
                let text = sub.text.clone();

                async move {
                    if fail.load(Ordering::SeqCst) {
                        let msg = "401 unauthorized: please run claude auth login";
                        let _ = tx.send(ClientEvent::main_transcript(
                            TranscriptEvent::AssistantTextDelta(msg.to_string()),
                        ));
                        return Err(ChatError::auth_required(msg));
                    }

                    let _ = tx.send(ClientEvent::main_transcript(
                        TranscriptEvent::AssistantTextDelta(format!("Authenticated reply: {text}")),
                    ));

                    end_turn_ok()
                }
            })
        })
        .build_factory();

    let mut h = AppTestHarness::with_factory(factory, cx);
    h.wait_ready().await;
    let ws_dir = TempDir::new().expect("ws dir");
    let claude_id = ProviderId::from("claude");

    let (_ws, chat) = h.create_workspace_and_chat(
        ws_dir.path(),
        Some("Auth Lab"),
        Some(claude_id.clone()),
        Some("Claude Auth"),
    );

    h.submit_prompt("Say hello");

    assert!(
        wait_until(h.visual_cx, 120, 15, |vcx| {
            vcx.debug_bounds("auth-required-card").is_some()
        })
        .await
    );
    assert!(h.bounds("auth-required-error-detail").is_some());
    assert!(h.bounds("composer-last-error-banner").is_none());

    let chat_view = h.active_chat_view();

    let (assistant_count, notice_count) = chat_view.read_with(h.visual_cx, |pane, _| {
        (
            pane.rows()
                .iter()
                .filter(|r| matches!(r.as_ref(), PreparedRow::AssistantMarkdown(_)))
                .count(),
            pane.rows()
                .iter()
                .filter(|r| matches!(r.as_ref(), PreparedRow::Notice(_)))
                .count(),
        )
    });
    assert_eq!((assistant_count, notice_count), (0, 0));

    let store = h.store();

    let phase_of = |vcx: &mut gpui::VisualTestContext| {
        store.read_with(vcx, |s, _| {
            s.chats()
                .iter()
                .find(|entry| entry.chat_id == chat.chat_id)
                .map(|entry| entry.phase)
        })
    };
    assert_eq!(phase_of(h.visual_cx), Some(ChatPhase::AuthRequired));

    // 1. Copy login command.
    h.click("auth-copy-command-btn");

    assert_eq!(
        h.visual_cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .as_deref(),
        Some("claude auth login")
    );

    // 2. Open Provider Settings directly on Claude.
    h.click("auth-open-settings-btn");

    let (settings_open, dialog) = h.view.update(h.visual_cx, |v, cx| {
        (
            v.overlays().read(cx).is_settings_open(),
            v.settings_dialog(cx),
        )
    });
    assert!(settings_open);
    assert_eq!(
        dialog.read_with(h.visual_cx, |d, _| d.section()),
        SettingsSection::Providers
    );

    let providers_panel = dialog.update(h.visual_cx, |d, cx| d.providers_panel_for_test(cx));
    assert_eq!(
        providers_panel.read_with(h.visual_cx, |p, _| p.selected_provider_id_for_test()),
        Some(claude_id)
    );

    // 3. Close settings, resolve credentials, and reconnect.
    let overlays = h.overlays();
    overlays.update(h.visual_cx, |ov, cx| ov.dismiss_dialogs(cx));
    h.visual_cx
        .background_executor
        .timer(Duration::from_millis(250))
        .await;
    h.visual_cx.run_until_parked();

    fail_prompt.store(false, Ordering::SeqCst);
    assert_eq!(handle.spawn_count(), 1);
    click_debug_no_park(h.visual_cx, "auth-reconnect-btn");

    assert!(
        wait_until(h.visual_cx, 120, 15, |vcx| {
            phase_of(vcx) == Some(ChatPhase::Ready)
                && vcx.debug_bounds("auth-required-card").is_none()
        })
        .await
    );
    assert_eq!(handle.spawn_count(), 2);
}

#[gpui::test]
async fn auth_required_during_startup_resume_shows_card_and_retries_prompt(
    cx: &mut TestAppContext,
) {
    let fail_init = Arc::new(AtomicBool::new(true));
    let fail_init_cb = Arc::clone(&fail_init);

    let (factory, handle) = ScriptedAgentClient::builder()
        .on_initialize(move || {
            if fail_init_cb.load(Ordering::SeqCst) {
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
        .default_turn(|sub| TurnScript::Reply(format!("Recovered answer: {}", sub.text)))
        .build_factory();

    let mut h = AppTestHarness::with_factory(factory, cx);
    h.wait_ready().await;
    let ws_dir = TempDir::new().expect("ws dir");

    let (_ws, chat) = h.create_workspace_and_chat(
        ws_dir.path(),
        Some("Codex Lab"),
        Some(ProviderId::from("codex")),
        Some("Codex Startup Auth"),
    );

    h.submit_prompt("Check auth recovery");

    assert!(
        wait_until(h.visual_cx, 120, 15, |vcx| {
            vcx.debug_bounds("auth-required-card").is_some()
        })
        .await
    );
    assert!(h.bounds("auth-required-error-detail").is_some());
    assert!(
        h.overlays()
            .read_with(h.visual_cx, |ov, cx| ov.toasts.read(cx).is_empty())
    );
    assert_eq!(
        h.store().read_with(h.visual_cx, |s, _| {
            s.chats()
                .iter()
                .find(|entry| entry.chat_id == chat.chat_id)
                .map(|entry| entry.phase)
        }),
        Some(ChatPhase::AuthRequired)
    );

    fail_init.store(false, Ordering::SeqCst);
    click_debug_no_park(h.visual_cx, "auth-reconnect-btn");
    let chat_view = h.active_chat_view();

    assert!(
        wait_until(h.visual_cx, 120, 15, |vcx| {
            chat_view.read_with(vcx, |pane, _| {
                pane.rows()
                    .iter()
                    .any(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
            })
        })
        .await
    );
    assert!(handle.spawn_count() >= 2);
    assert!(h.bounds("auth-required-card").is_none());

    let reply = chat_view.read_with(h.visual_cx, |pane, _| {
        pane.rows().iter().find_map(|row| match row.as_ref() {
            PreparedRow::AssistantMarkdown(a) => a.preview_text.as_ref().map(ToString::to_string),
            _ => None,
        })
    });

    assert_eq!(
        reply.as_deref(),
        Some("Recovered answer: Check auth recovery")
    );
}

#[gpui::test]
async fn question_wizard_shortcuts_collapse_validation_and_stacked_cards(cx: &mut TestAppContext) {
    #[derive(Default)]
    struct WizardOutcomes {
        question: Option<QuestionDecision>,
        permissions: Vec<(String, PermissionDecision)>,
        urls: Vec<(String, UrlDecision)>,
    }

    let outcomes = Arc::new(Mutex::new(WizardOutcomes::default()));
    let outcomes_turn = Arc::clone(&outcomes);

    let (factory, _handle) = ScriptedAgentClient::builder()
        .on_next_turn(TurnScript::custom(move |_sub, tx| {
            let outcomes = Arc::clone(&outcomes_turn);

            async move {
                let mut staging = question_option("staging", "Staging");
                staging.description = Some("Preview cluster".to_string());
                staging.recommended = Some(true);

                let mut f_env = question_field_single(
                    "env",
                    "Deploy to **staging** or `prod`?",
                    vec![staging, question_option("prod", "Production")],
                );
                f_env.header = Some("Target".to_string());
                f_env.allow_other = true;

                let mut f_confirm =
                    question_field_single("confirm", "Run smoke checks after rollout?", Vec::new());
                f_confirm.header = Some("Confirm".to_string());
                f_confirm.input_type = QuestionFieldType::Boolean;

                let mut f_retries = question_field_text("retries", "Optional retry count", false);
                f_retries.header = Some("Retries".to_string());
                f_retries.input_type = QuestionFieldType::Integer;

                let mut f_checks = question_field_multi(
                    "checks",
                    "Pick exactly two verification steps",
                    vec![
                        question_option("lint", "Lint"),
                        question_option("test", "Unit tests"),
                        question_option("bench", "Benchmarks"),
                    ],
                );
                f_checks.header = Some("Checks".to_string());
                f_checks.min_items = Some(2);
                f_checks.max_items = Some(2);

                let mut wizard = question_prompt(
                    "q-wizard-1",
                    QuestionPromptSource::ElicitationForm,
                    vec![f_env, f_confirm, f_retries, f_checks],
                );
                wizard.message = Some("Configure release options".to_string());
                wizard.subagent_label = Some("deployer".to_string());

                let (q_tx, q_rx) = oneshot::channel();
                let _ = tx.send(ClientEvent::QuestionRequested {
                    prompt: wizard,
                    responder: q_tx,
                });
                outcomes.lock().question = Some(q_rx.await.unwrap_or(QuestionDecision::Cancelled));

                let (p1_tx, p1_rx) = oneshot::channel();
                let (p2_tx, p2_rx) = oneshot::channel();
                let (u1_tx, u1_rx) = oneshot::channel();
                let (u2_tx, u2_rx) = oneshot::channel();

                let mut p1 = permission_prompt(
                    "perm-stack-1",
                    "tc-stack-1",
                    "Run cargo test",
                    Some("cargo test"),
                );

                p1.options = vec![PermissionOption {
                    option_id: "allow_a".to_string(),
                    name: "Allow A".to_string(),
                    option_type: PermissionOptionType::AllowOnce,
                    warning: Some("Runs local build scripts".to_string()),
                }];

                let _ = tx.send(ClientEvent::PermissionRequested {
                    prompt: p1,
                    responder: p1_tx,
                });

                let mut p2 =
                    permission_prompt("perm-stack-2", "tc-stack-2", "Proceed with cleanup?", None);
                p2.tool_type = ToolCallType::Other;
                p2.is_question = true;
                p2.subagent_label = Some("worker".to_string());

                p2.options = vec![PermissionOption {
                    option_id: "allow_b".to_string(),
                    name: "Proceed".to_string(),
                    option_type: PermissionOptionType::AllowOnce,
                    warning: None,
                }];

                let _ = tx.send(ClientEvent::PermissionRequested {
                    prompt: p2,
                    responder: p2_tx,
                });

                let _ = tx.send(ClientEvent::UrlRequested {
                    prompt: url_prompt(
                        "url-stack-1",
                        "Sign in to GitHub",
                        "https://github.com/login",
                        "github.com",
                    ),
                    responder: u1_tx,
                });

                let _ = tx.send(ClientEvent::UrlRequested {
                    prompt: url_prompt(
                        "url-stack-2",
                        "Sign in to Linear",
                        "https://linear.app/login",
                        "linear.app",
                    ),
                    responder: u2_tx,
                });

                let (r_p1, r_p2, r_u1, r_u2) = tokio::join!(p1_rx, p2_rx, u1_rx, u2_rx);

                {
                    let mut guard = outcomes.lock();
                    guard.permissions.push((
                        "perm-stack-1".into(),
                        r_p1.unwrap_or(PermissionDecision::Cancelled),
                    ));

                    guard.permissions.push((
                        "perm-stack-2".into(),
                        r_p2.unwrap_or(PermissionDecision::Cancelled),
                    ));
                    guard
                        .urls
                        .push(("url-stack-1".into(), r_u1.unwrap_or(UrlDecision::Cancelled)));
                    guard
                        .urls
                        .push(("url-stack-2".into(), r_u2.unwrap_or(UrlDecision::Cancelled)));
                }

                let _ = tx.send(ClientEvent::main_transcript(
                    TranscriptEvent::AssistantTextDelta(
                        "Wizard and stacked cards completed.".to_string(),
                    ),
                ));

                end_turn_ok()
            }
        }))
        .build_factory();

    let mut h = AppTestHarness::with_factory(factory, cx);
    h.wait_ready().await;
    let ws_path = h.temp_dir.path().to_path_buf();
    h.create_workspace_and_chat(&ws_path, Some("Wizard"), None, Some("Wizard Chat"));
    let composer = h.composer();
    h.submit_prompt("Run wizard");

    assert!(
        wait_until(h.visual_cx, 100, 15, |vcx| {
            vcx.debug_bounds("question-prompt-card").is_some()
        })
        .await
    );

    assert!(h.bounds("question-step-counter").is_some());
    assert!(h.bounds("question-opt:env:prod").is_some());
    assert!(h.bounds("question-other-box").is_some());
    assert!(h.bounds("question-opt:confirm:true").is_none());

    let expanded_height = composer.read_with(h.visual_cx, |c, cx| c.desired_height(cx));

    // Esc collapses card with spring transition and unmounts body once settled.
    h.visual_cx.simulate_keystrokes("escape");
    h.visual_cx.run_until_parked();
    assert!(h.bounds("question-card-collapsed").is_some());
    assert!(h.bounds("question-prompt-card").is_none());
    assert!(h.bounds("question-body-reveal").is_some());

    let exit_ms = CollapsibleMotion::EXIT_DURATION.as_millis() as u64 + 60;
    let _ = h.step_frame(exit_ms);
    assert!(h.bounds("question-body-reveal").is_none());
    assert!(composer.read_with(h.visual_cx, |c, cx| c.desired_height(cx)) < expanded_height);

    // Click collapsed bar to expand back.
    let collapsed_bar = h.bounds("question-card-collapsed").expect("collapsed bar");
    h.visual_cx.simulate_click(
        point(collapsed_bar.origin.x + px(40.0), collapsed_bar.center().y),
        Modifiers::none(),
    );
    h.visual_cx.run_until_parked();
    h.advance_frames(8, 45);
    assert!(h.bounds("question-prompt-card").is_some());
    assert!(h.bounds("question-form-body").is_some());

    // Header toggle collapse + mid-flight expand.
    let header = h.bounds("question-header-toggle").expect("header toggle");
    h.visual_cx.simulate_click(
        point(header.origin.x + px(28.0), header.center().y),
        Modifiers::none(),
    );
    h.visual_cx.run_until_parked();
    assert!(h.bounds("question-card-collapsed").is_some());
    h.click("question-header-toggle");
    h.advance_frames(6, 45);
    assert!(h.bounds("question-prompt-card").is_some());

    // Step 1 ("2" -> Production) -> Step 2 ("1" -> true) -> Step 3 (Optional Integer).
    for key in ["2", "1"] {
        h.visual_cx.simulate_keystrokes(key);
        h.visual_cx.run_until_parked();
        h.visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(220));
        h.visual_cx.run_until_parked();
    }

    assert!(h.bounds("question-skip-btn").is_some());

    // Step 3 validation: non-integer shows error; clearing restores valid Skip.
    h.visual_cx.simulate_input("3.5");
    h.visual_cx.run_until_parked();
    assert!(h.bounds("question-validation-error").is_some());
    h.visual_cx
        .simulate_keystrokes("backspace backspace backspace");
    h.visual_cx.run_until_parked();
    assert!(h.bounds("question-validation-error").is_none());

    // Skip -> Step 4, test Back and Skip again.
    h.click("question-skip-btn");
    assert!(h.bounds("question-opt:checks:lint").is_some());
    h.click("question-back-btn");
    assert!(h.bounds("question-skip-btn").is_some());
    h.click("question-skip-btn");

    // Step 4 MultiSelect min=2/max=2 validation + Enter submit.
    for (key, expect_err) in [("1", true), ("2", false), ("3", true), ("3", false)] {
        h.visual_cx.simulate_keystrokes(key);
        h.visual_cx.run_until_parked();
        assert_eq!(h.bounds("question-validation-error").is_some(), expect_err);
    }

    h.visual_cx.simulate_keystrokes("enter");

    assert!(
        wait_until(h.visual_cx, 100, 15, |vcx| {
            vcx.debug_bounds("permission-card:perm-stack-1").is_some()
                && vcx.debug_bounds("permission-card:perm-stack-2").is_some()
                && vcx.debug_bounds("url-cancel:url-stack-1").is_some()
                && vcx.debug_bounds("url-decline:url-stack-2").is_some()
        })
        .await
    );

    let expected_q = BTreeMap::from([
        ("env".to_string(), Value::String("prod".to_string())),
        ("confirm".to_string(), Value::Bool(true)),
        (
            "checks".to_string(),
            Value::Array(vec![
                Value::String("lint".to_string()),
                Value::String("test".to_string()),
            ]),
        ),
    ]);

    assert_eq!(
        outcomes.lock().question,
        Some(QuestionDecision::Accepted {
            answers: expected_q,
        })
    );
    assert!(h.bounds("prompt-cards-stack").is_some());

    h.click("permission-cancel:perm-stack-1");
    h.click("permission-opt:allow_b");

    assert!(
        wait_until(h.visual_cx, 40, 10, |vcx| {
            vcx.debug_bounds("url-cancel:url-stack-1").is_some()
        })
        .await
    );

    h.click("url-cancel:url-stack-1");
    click_debug_no_park(h.visual_cx, "url-decline:url-stack-2");

    assert!(wait_until(h.visual_cx, 100, 15, |_| outcomes.lock().urls.len() == 2).await);
    let final_outcomes = outcomes.lock();

    assert_eq!(
        final_outcomes.permissions,
        vec![
            ("perm-stack-1".into(), PermissionDecision::Cancelled),
            (
                "perm-stack-2".into(),
                PermissionDecision::Selected {
                    option_id: "allow_b".into(),
                },
            ),
        ]
    );
    assert_eq!(
        final_outcomes.urls,
        vec![
            ("url-stack-1".into(), UrlDecision::Cancelled),
            ("url-stack-2".into(), UrlDecision::Declined),
        ]
    );
}

#[gpui::test]
async fn question_card_wraps_long_text_and_folds_optional_freeform_inline(cx: &mut TestAppContext) {
    let answer_out = Arc::new(Mutex::new(None::<QuestionDecision>));
    let answer_turn = Arc::clone(&answer_out);

    let (factory, _handle) = ScriptedAgentClient::builder()
        .on_next_turn(TurnScript::custom(move |_sub, tx| {
            let answer_out = Arc::clone(&answer_turn);

            async move {
                let q1_text = "新增的「Chat transcript 字体大小」希望覆盖对话中的哪些区域？（目前用户气泡与助手 Markdown 正文已由「Chat font size」控制，默认 14px，为了测试超长标题在卡片头部是否会自动换行而不会覆盖右侧进度提示或超出卡片边界，这里额外补充一段较长的说明文本）";
                let q2_text = "过程记录中不同层级文字应如何跟随该字号变化？";

                let mut opt_all = question_option(
                    "all",
                    "(Recommended) 对话流中的所有过程/工具记录（思考过程、工具调用步骤与输入输出、任务清单、后台任务、子代理、产物与 Diff 摘要等，这是一段专门用来验证超长单选选项文本能够在不超出右侧快捷键角标和卡片边框的情况下自动换行的测试文案）",
                );
                opt_all.recommended = Some(true);

                let mut f_q1 = question_field_single(
                    "q1",
                    q1_text,
                    vec![
                        opt_all,
                        question_option(
                            "workgroup",
                            "仅 WorkGroup（思考过程文本、Worked for 标题、工具调用行及输入输出框）",
                        ),
                    ],
                );
                f_q1.header = Some(q1_text.to_string());
                f_q1.required = false;

                let mut opt_scale = question_option("scale", "按固定差值联动缩放");
                opt_scale.recommended = Some(true);
                let mut f_q2 = question_field_single("q2", q2_text, vec![opt_scale]);
                f_q2.header = Some(q2_text.to_string());
                f_q2.required = false;

                let questions = fold_optional_freeform_fields(vec![
                    f_q1,
                    question_field_text("q1_freeform", &format!("Optional free-form answer to: {q1_text}"), false),
                    f_q2,
                    question_field_text("q2_freeform", &format!("Optional free-form answer to: {q2_text}"), false),
                ]);

                let mut prompt = question_prompt(
                    "q-wrap-fold-1",
                    QuestionPromptSource::ElicitationForm,
                    questions,
                );
                prompt.message = Some("The agent has 2 questions.".to_string());

                let (q_tx, q_rx) = oneshot::channel();
                let _ = tx.send(ClientEvent::QuestionRequested {
                    prompt,
                    responder: q_tx,
                });
                *answer_out.lock() = Some(q_rx.await.unwrap_or(QuestionDecision::Cancelled));

                end_turn_ok()
            }
        }))
        .build_factory();

    let mut h = AppTestHarness::with_factory(factory, cx);
    h.wait_ready().await;
    let ws_path = h.temp_dir.path().to_path_buf();
    h.create_workspace_and_chat(&ws_path, Some("Repo"), None, Some("Wrap Chat"));
    h.submit_prompt("ask me");

    assert!(
        wait_until(h.visual_cx, 100, 15, |vcx| {
            vcx.debug_bounds("question-prompt-card").is_some()
        })
        .await
    );

    let card = h.bounds("question-prompt-card").expect("card");
    let title = h.bounds("question-header-title").expect("title");
    let right = h.bounds("question-header-right").expect("header right");
    let opt_row = h.bounds("question-opt:q1:all").expect("opt row");
    let opt_label = h.bounds("question-opt-label:q1:all").expect("opt label");
    let opt_kbd = h.bounds("question-opt-kbd:q1:all").expect("opt kbd");
    let other_box = h.bounds("question-other-box").expect("other box");

    assert!(title.right() <= right.left() + px(1.0));
    assert!(title.right() <= card.right() + px(1.0));
    assert!(opt_label.right() <= opt_kbd.left() + px(1.0));
    assert!(
        opt_label.right() <= opt_row.right() + px(1.0) && opt_row.right() <= card.right() + px(1.0)
    );
    assert!(opt_row.size.height > px(42.0));
    assert!(other_box.top() > opt_row.bottom());

    h.click("question-other-box");
    h.visual_cx.simulate_input("自定义范围");
    h.visual_cx.simulate_keystrokes("enter");
    h.visual_cx.run_until_parked();
    assert!(h.bounds("question-opt:q2:scale").is_some());

    h.visual_cx.simulate_keystrokes("1");
    h.visual_cx.run_until_parked();
    h.visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(240));
    h.visual_cx.run_until_parked();
    assert!(pump_until(h.visual_cx, |_| answer_out.lock().is_some()).await);

    let expected = BTreeMap::from([
        (
            "q1_freeform".to_string(),
            Value::String("自定义范围".to_string()),
        ),
        ("q2".to_string(), Value::String("scale".to_string())),
    ]);

    assert_eq!(
        answer_out.lock().clone(),
        Some(QuestionDecision::Accepted { answers: expected })
    );
}

#[gpui::test]
async fn proceed_artifact_submits_prompt_without_reentrant_panic_or_clearing_draft(
    cx: &mut TestAppContext,
) {
    let (factory, handle) = ScriptedAgentClient::builder()
        .default_turn(|sub| TurnScript::Reply(format!("Proceeding: {}", sub.text)))
        .build_factory();

    let mut h = AppTestHarness::with_factory(factory, cx);
    h.wait_ready().await;
    let ws_dir = TempDir::new().expect("ws dir");

    let (_ws, chat) = h.create_workspace_and_chat(
        ws_dir.path(),
        Some("Artifact Lab"),
        Some(ProviderId::from("claude")),
        Some("Plan Chat"),
    );

    let chat_view = h.active_chat_view();
    let composer = h.composer();
    composer.update_in(h.visual_cx, |c, window, cx| {
        c.set_draft_text("Unsent follow-up notes", window, cx);
    });
    h.visual_cx.run_until_parked();

    chat_view.update(h.visual_cx, |_pane, cx| {
        cx.emit(ChatViewEvent::ProceedArtifact {
            chat_id: chat.chat_id.clone(),
            artifact_id: SharedString::from("plan-1"),
            title: SharedString::from("implementation_plan.md"),
            path: None,
        });
    });

    assert!(pump_until(h.visual_cx, |_| !handle.recorded_prompts().is_empty()).await);

    let sent: Vec<String> = handle
        .recorded_prompts()
        .into_iter()
        .map(|p| p.text)
        .collect();
    assert_eq!(sent, vec!["Proceed with implementation_plan.md"]);
    assert_eq!(
        composer.read_with(h.visual_cx, |c, cx| c.draft_text(cx)),
        "Unsent follow-up notes"
    );
}

#[gpui::test]
async fn async_and_optional_question_cards_lifecycle_and_focus(cx: &mut TestAppContext) {
    let steer_notify = Arc::new(Notify::new());
    let optional_decision = Arc::new(Mutex::new(None::<QuestionDecision>));
    let steer_notify_turn = Arc::clone(&steer_notify);
    let steer_notify_cb = Arc::clone(&steer_notify);
    let optional_turn = Arc::clone(&optional_decision);

    let (factory, handle) = ScriptedAgentClient::builder()
        .capabilities(ClientCapabilities {
            steering_mode: Some(SteeringMode::Extension),
            ..ClientCapabilities::default()
        })
        .external_chat_id("ext-async-ui-1")
        .on_steer(move |_sub| {
            steer_notify_cb.notify_one();
            SteerOutcome::Steered
        })
        .on_next_turn(TurnScript::custom(move |_sub, tx| {
            let steer_notify = Arc::clone(&steer_notify_turn);
            let optional_decision = Arc::clone(&optional_turn);

            async move {
                let mut f_async = question_field_single(
                    "q_0",
                    "Which target cluster?",
                    vec![
                        question_option("Staging", "Staging"),
                        question_option("Prod", "Prod"),
                    ],
                );
                f_async.allow_other = true;

                let mut async_prompt = question_prompt(
                    &async_question_request_id("async-ui-1"),
                    QuestionPromptSource::AsyncMessage,
                    vec![f_async],
                );
                async_prompt.delivery_mode = QuestionPromptDeliveryMode::Async;
                async_prompt.source_message_id = Some("async-ui-1".to_string());

                let _ = tx.send(ClientEvent::AsyncQuestionMessage {
                    message_id: "async-ui-1".to_string(),
                    text: "Which target cluster?\n- Staging\n- Prod".to_string(),
                    prompt: async_prompt,
                });

                steer_notify.notified().await;

                let mut f_opt = question_field_single(
                    "fmt",
                    "Run formatter?",
                    vec![question_option("Yes", "Yes")],
                );
                f_opt.header = Some("Format".to_string());
                f_opt.allow_other = true;

                let mut opt_prompt = question_prompt(
                    "opt-ui-1",
                    QuestionPromptSource::ElicitationForm,
                    vec![f_opt],
                );
                opt_prompt.delivery_mode = QuestionPromptDeliveryMode::Optional;

                let (opt_tx, opt_rx) = oneshot::channel();
                let _ = tx.send(ClientEvent::QuestionRequested {
                    prompt: opt_prompt,
                    responder: opt_tx,
                });
                *optional_decision.lock() =
                    Some(opt_rx.await.unwrap_or(QuestionDecision::Cancelled));

                end_turn_ok()
            }
        }))
        .build_factory();

    let mut h = AppTestHarness::with_factory(factory, cx);
    h.wait_ready().await;
    let ws_path = h.temp_dir.path().to_path_buf();
    h.create_workspace_and_chat(&ws_path, Some("AsyncQ"), None, Some("Async UI"));
    let composer = h.composer();

    composer.update_in(h.visual_cx, |composer, window, cx| {
        let handle = composer.input_focus_handle(cx);
        window.focus(&handle, cx);
        composer.set_draft_text("Start async question flow", window, cx);
        composer.submit_current(window, cx);
        window.focus(&handle, cx);
    });

    // 1. Async question arrives expanded without stealing composer focus.
    assert!(
        wait_until(h.visual_cx, 100, 15, |vcx| {
            vcx.debug_bounds("question-prompt-card").is_some()
                && vcx.debug_bounds("question-async-badge").is_some()
                && vcx.debug_bounds("question-answer-later-btn").is_some()
        })
        .await
    );
    assert!(
        h.visual_cx
            .update(|window, cx| composer.read(cx).input_focus_handle(cx).is_focused(window))
    );

    // 2. "Answer later" hides card while transcript keeps reopen button.
    click_debug_no_park(h.visual_cx, "question-answer-later-btn");

    assert!(
        wait_until(h.visual_cx, 100, 15, |vcx| {
            vcx.debug_bounds("question-prompt-card").is_none()
                && vcx
                    .debug_bounds("reopen-async-question-btn:async-ui-1")
                    .is_some()
        })
        .await
    );

    // 3. Reopen -> select Staging & submit -> steers turn and shows Optional question next.
    click_debug_no_park(h.visual_cx, "reopen-async-question-btn:async-ui-1");

    assert!(
        wait_until(h.visual_cx, 100, 15, |vcx| {
            vcx.debug_bounds("question-prompt-card").is_some()
        })
        .await
    );

    h.click("question-opt:q_0:Staging");
    click_debug_no_park(h.visual_cx, "question-submit-btn");

    assert!(
        wait_until(h.visual_cx, 100, 15, |vcx| {
            vcx.debug_bounds("question-optional-badge").is_some()
                && vcx.debug_bounds("question-skip-optional-btn").is_some()
        })
        .await
    );

    let steered = handle.recorded_steers();
    assert_eq!(steered.len(), 1);
    let parsed = parse_async_question_reply_message(&steered[0].text).expect("steered reply");
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].answer, "Staging");
    assert!(h.bounds("reopen-async-question-btn:async-ui-1").is_none());

    // 4. Skip optional question -> delivers Declined.
    click_debug_no_park(h.visual_cx, "question-skip-optional-btn");
    assert!(wait_until(h.visual_cx, 100, 15, |_| optional_decision.lock().is_some()).await);
    assert_eq!(*optional_decision.lock(), Some(QuestionDecision::Declined));
}
