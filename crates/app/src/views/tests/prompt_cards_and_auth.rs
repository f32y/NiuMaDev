use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui::{SharedString, TestAppContext};
use nmd_base::id::{ProviderId, ToolCallId};
use nmd_chat::agent_client::{
    ClientEvent, PermissionDecision, PromptOutcome, PromptStopReason, QuestionDecision,
    ToolCallNormalizedMeta, ToolCallUpdateData, TranscriptEvent, UrlDecision,
};
use nmd_chat::error::ChatError;
use nmd_chat::test_support::{ScriptedAgentClient, ScriptedAgentFactoryExt, TurnScript};
use nmd_chat_ui::{ChatViewEvent, PreparedRow};
use nmd_protocol::chat::{
    ChatPhase, PermissionPrompt, PlanStep, PlanStepStatus, QuestionPrompt, QuestionPromptSource,
    ToolCallStatus, ToolCallType, UrlPrompt,
};
use nmd_protocol::fixtures::{
    permission_prompt, question_field_single, question_option, question_prompt, url_prompt,
};
use nmd_ui::CollapsibleMotion;
use parking_lot::Mutex;
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::{mpsc, oneshot};

use super::super::settings_dialog::SettingsSection;
use super::super::test_support::{AppTestHarness, pump_until, wait_until};

fn end_turn_ok() -> Result<PromptOutcome, ChatError> {
    Ok(PromptOutcome {
        stop_reason: PromptStopReason::EndTurn,
        usage: None,
    })
}

fn plan_step(content: &str, status: PlanStepStatus) -> PlanStep {
    PlanStep {
        content: content.to_string(),
        status,
        priority: None,
    }
}

async fn request_permission(
    tx: &mpsc::UnboundedSender<ClientEvent>,
    prompt: PermissionPrompt,
) -> PermissionDecision {
    let (resp_tx, resp_rx) = oneshot::channel();
    let _ = tx.send(ClientEvent::PermissionRequested {
        prompt,
        responder: resp_tx,
    });

    resp_rx.await.unwrap_or(PermissionDecision::Cancelled)
}

async fn request_question(
    tx: &mpsc::UnboundedSender<ClientEvent>,
    prompt: QuestionPrompt,
) -> QuestionDecision {
    let (resp_tx, resp_rx) = oneshot::channel();
    let _ = tx.send(ClientEvent::QuestionRequested {
        prompt,
        responder: resp_tx,
    });

    resp_rx.await.unwrap_or(QuestionDecision::Cancelled)
}

async fn request_url(tx: &mpsc::UnboundedSender<ClientEvent>, prompt: UrlPrompt) -> UrlDecision {
    let (resp_tx, resp_rx) = oneshot::channel();
    let _ = tx.send(ClientEvent::UrlRequested {
        prompt,
        responder: resp_tx,
    });

    resp_rx.await.unwrap_or(UrlDecision::Cancelled)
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
                    plan_step("Inspect command", PlanStepStatus::Completed),
                    plan_step("Await confirmation", PlanStepStatus::InProgress),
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
                let perm_decision = request_permission(
                    &tx,
                    permission_prompt("perm-req-1", "tc-perm-1", "Run ls -la", Some("ls -la")),
                )
                .await;
                outcomes.lock().permission = Some(perm_decision);

                // 2. Question form roundtrip.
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
                outcomes.lock().question = Some(request_question(&tx, q_prompt).await);

                // 3. URL elicitation roundtrip.
                outcomes.lock().url = Some(
                    request_url(
                        &tx,
                        url_prompt(
                            "url-req-1",
                            "Authorize OAuth sign-in",
                            "https://example.com/oauth",
                            "example.com",
                        ),
                    )
                    .await,
                );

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
                    plan_step("Inspect command", PlanStepStatus::Completed),
                    plan_step("Await confirmation", PlanStepStatus::Completed),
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

    h.wait_visible("permission-prompt-card").await;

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
    h.click_no_park("permission-opt:allow_once");

    h.wait_visible("question-prompt-card").await;

    assert_eq!(
        outcomes.lock().permission,
        Some(PermissionDecision::Selected {
            option_id: "allow_once".to_string(),
        })
    );

    // Select Production -> UrlPrompt appears.
    h.click("question-opt:target:prod");
    h.click_no_park("question-submit-btn");

    h.wait_visible("url-prompt-card").await;

    let expected_answers =
        BTreeMap::from([("target".to_string(), Value::String("prod".to_string()))]);

    assert_eq!(
        outcomes.lock().question,
        Some(QuestionDecision::Accepted {
            answers: expected_answers,
        })
    );

    // Decline URL -> long reply docks PlanBar.
    h.click_no_park("url-decline-btn");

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

    h.wait_active_phase(ChatPhase::Ready).await;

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

    h.wait_visible("auth-required-card").await;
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
    h.click_no_park("auth-reconnect-btn");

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
