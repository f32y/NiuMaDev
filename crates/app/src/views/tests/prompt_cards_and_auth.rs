use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui::{SharedString, TestAppContext};
use nmd_base::id::ProviderId;
use nmd_chat::agent_client::{ClientEvent, PromptOutcome, PromptStopReason, TranscriptEvent};
use nmd_chat::error::ChatError;
use nmd_chat::test_support::{ScriptedAgentClient, ScriptedAgentFactoryExt, TurnScript};
use nmd_chat_ui::{ChatViewEvent, PreparedRow};
use nmd_protocol::chat::ChatPhase;
use tempfile::TempDir;

use super::super::settings_dialog::SettingsSection;
use super::super::test_support::{AppTestHarness, pump_until, wait_until};

fn end_turn_ok() -> Result<PromptOutcome, ChatError> {
    Ok(PromptOutcome {
        stop_reason: PromptStopReason::EndTurn,
        usage: None,
    })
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
