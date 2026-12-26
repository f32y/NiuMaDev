mod fake_agent;
mod fork_and_queue;

use std::sync::Arc;

use nmd_chat::mcp::post_mcp_loopback_request;
use nmd_protocol::chat::{ChatPhase, ContextUsage, PermissionOptionType, TranscriptItem};
use nmd_storage::provider::{AntigravityProviderOptions, ProviderOptions};
use parking_lot::Mutex;
use serde_json::{Value, json};

use self::fake_agent::{FakeAgentState, InMemoryAcpFactory};
use crate::common::conformance::{
    ConfigRollbackSpec, InteractiveConformanceSpec, TitleConformanceSpec,
    assert_additional_dirs_lifecycle_conformance, assert_config_mutations_and_rollback_conformance,
    assert_driver_lifecycle_conformance, assert_hibernate_and_resume,
    assert_interactive_cancel_and_auth_conformance,
    assert_session_title_lock_and_rename_conformance, assert_slow_cancel_pauses_queue,
};
use crate::common::{
    BackendTestHarness, assistant_text, has_config_value, make_provider, select_permission,
    snapshot, wait_for_permission, wait_for_turn_count, wait_until_phase,
};

type AcpHarness = BackendTestHarness<Arc<Mutex<FakeAgentState>>>;

async fn setup_test_harness(coalesce_ms: u64) -> AcpHarness {
    let (factory, agent_state) = InMemoryAcpFactory::new();

    let provider = make_provider(
        "antigravity",
        "Antigravity",
        "antigravity",
        true,
        0,
        ProviderOptions::Antigravity(AntigravityProviderOptions {
            binary_path: "agy".to_string(),
            ..AntigravityProviderOptions::default()
        }),
        Vec::new(),
    );

    BackendTestHarness::start(
        "ws-1",
        "Test Workspace",
        None,
        provider,
        factory,
        coalesce_ms,
        agent_state,
    )
    .await
}

#[tokio::test]
async fn end_to_end_acp_streaming_mcp_hibernate_resume_and_fork() {
    let harness = setup_test_harness(16).await;
    let chat = harness.create_chat(Some("E2E Chat"), true).await;
    let chat_id = chat.chat_id();

    let (initial_snap, mut patches_rx) = harness
        .runtime
        .attach_chat(&chat_id, None)
        .await
        .expect("attach chat");
    assert_eq!(initial_snap.slots.phase, ChatPhase::Ready);
    assert_eq!(initial_snap.slots.supports_images, Some(true));
    assert_eq!(initial_snap.slots.config_options.len(), 1);
    assert_eq!(initial_snap.slots.config_options[0].id, "mode");

    // 1. Streaming + unknown sessionUpdate tolerance + plan + usage.
    harness.submit_and_wait(&chat, "stream_and_tools", 1).await;
    let snap1 = snapshot(&chat).await;
    let reply1 = assistant_text(&snap1);

    assert!(reply1.contains("tok0 ") && reply1.contains("tok24 "));
    assert_eq!(snap1.slots.plan.len(), 2);
    assert_eq!(
        snap1.slots.usage,
        Some(ContextUsage::new(1200, 200_000)),
        "PromptResponse.usage must not overwrite session usage_update window"
    );

    let mut received_patches = 0usize;

    while patches_rx.try_recv().is_ok() {
        received_patches += 1;
    }

    assert!(received_patches > 0);

    // 2. Built-in MCP html_render roundtrip triggered by the ACP agent during a prompt turn.
    harness.submit_and_wait(&chat, "mcp_roundtrip", 2).await;
    let snap2 = snapshot(&chat).await;

    let html_ref = snap2
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::ToolCall(tc) => tc.html_render.clone(),
            _ => None,
        })
        .expect("tool call should include parsed HtmlRenderRef");
    assert_eq!(html_ref.title, "Sales Chart");
    assert_eq!(html_ref.height, 420);

    let stored_html = harness
        .html_renders
        .get(&html_ref.render_id)
        .expect("html render stored in HtmlRenderStore");
    assert!(stored_html.html.contains("<h1>Sales</h1>"));

    // 3. Mode and config option updates forward cleanly to ACP agent.
    assert_config_mutations_and_rollback_conformance(
        &harness.runtime,
        &chat,
        ConfigRollbackSpec {
            mode: Some("plan"),
            ordered_options: &[("thinking", "high")],
            ..ConfigRollbackSpec::default()
        },
        || {},
    )
    .await;

    assert_eq!(harness.state.lock().last_mode.as_deref(), Some("plan"));
    assert_eq!(
        harness.state.lock().last_config,
        Some(("thinking".to_string(), "high".to_string()))
    );

    // 4. Hibernate -> verify process released & MCP token revoked -> Resume restores transcript.
    let old_endpoint = harness
        .state
        .lock()
        .mcp_endpoints
        .get(chat.external_chat_id().as_str())
        .cloned()
        .expect("captured mcp endpoint");

    let _resumed = assert_hibernate_and_resume(&harness, &chat, true, async || {
        let revoked_call = post_mcp_loopback_request(
            &old_endpoint.0,
            &old_endpoint.1,
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }),
        )
        .await;

        assert!(
            revoked_call.is_err(),
            "revoked chat token must fail with 401"
        );
    })
    .await;

    // 5. Fork chat copies transcript prefix into a new persisted chat.
    let forked = harness.fork_chat(chat_id.clone(), Some(2), true).await;
    assert_ne!(forked.chat_id(), chat_id);
    assert_eq!(snapshot(&forked).await.items.len(), 3);
    harness.shutdown().await;
}

#[tokio::test]
async fn permission_and_form_elicitation_roundtrip() {
    let harness = setup_test_harness(0).await;

    assert_interactive_cancel_and_auth_conformance(
        &harness,
        InteractiveConformanceSpec {
            chat_title: None,
            prompt: "permission_and_question",
            permissions: &["allow_once"],
            check_permission: Some(|perm, phase| {
                assert_eq!(phase, ChatPhase::AwaitingPermission);
                assert_eq!(perm.options[0].option_type, PermissionOptionType::AllowOnce);
            }),
            question_answer: ("env", Value::String("prod".to_string())),
            check_question: Some(|q| {
                assert_eq!(q.questions.len(), 1);
                assert_eq!(q.questions[0].id, "env");
            }),
            url_host: None,
            slow_prompt: "slow_cancel",
            slow_needle: "working...",
            queued_prompt: "queued_after_cancel",
            cancel_expected_turns: 2,
            auth_prompt: "auth_error",
            auth_expected_turns: Some(3),
        },
        async |_chat, snap| {
            assert!(
                snap.items
                    .iter()
                    .any(|item| matches!(item, TranscriptItem::QuestionAnswer(_)))
            );
            assert_eq!(assistant_text(&snap), "perm=allow_once;env=prod");
        },
        |snap_paused| {
            assert_eq!(
                snap_paused.slots.usage,
                Some(ContextUsage::new(42_000, 1_000_000)),
                "cancelling a turn must preserve session context usage instead of resetting to 100%"
            );
        },
    )
    .await;

    harness.shutdown().await;
}

#[tokio::test]
async fn prompt_queue_auto_drain_cancel_pause_and_resume() {
    let harness = setup_test_harness(0).await;
    let chat = harness.create_chat(None, false).await;
    let chat_id = chat.chat_id();

    let snap_paused = assert_slow_cancel_pauses_queue(
        &harness.runtime,
        &chat,
        "slow_cancel",
        "working...",
        "queued_after_cancel",
        1,
    )
    .await;

    assert_eq!(
        snap_paused.slots.usage,
        Some(ContextUsage::new(42_000, 1_000_000)),
        "cancelling a turn must preserve session context usage instead of resetting to 100%"
    );

    // Resuming the queue runs the queued follow-up turn to completion.
    chat.resume_queue().await.expect("resume queue");
    wait_for_turn_count(&chat, 2).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;
    let snap_done = snapshot(&chat).await;
    assert_eq!(snap_done.slots.queue_paused_reason, None);
    assert_eq!(
        snap_done.slots.queued_prompts.as_ref().map(Vec::len),
        Some(0)
    );
    assert!(assistant_text(&snap_done).contains("echo:queued_after_cancel"));

    // Auth errors must move the chat into AuthRequired.
    harness.submit(&chat_id, "auth_error").await;
    wait_for_turn_count(&chat, 3).await;
    wait_until_phase(&chat, ChatPhase::AuthRequired).await;
    harness.shutdown().await;
}

#[tokio::test]
async fn acp_client_side_full_access_auto_approves_and_survives_mode_roundtrip() {
    let harness = setup_test_harness(16).await;
    let chat = harness.create_chat(Some("ACP Full Access"), false).await;
    let chat_id = chat.chat_id();

    // First toggle into client-side full-access must not send unknown "full-access" to ACP.
    harness.set_mode(&chat_id, "full-access").await;
    assert_eq!(harness.state.lock().last_mode.as_deref(), None);
    assert!(has_config_value(
        &chat.config_options(),
        "mode",
        "full-access"
    ));

    // Switch to plan, then back to full-access: must leave plan via "default" without sending
    // "full-access" to ACP.
    harness.set_mode(&chat_id, "plan").await;
    assert_eq!(harness.state.lock().last_mode.as_deref(), Some("plan"));

    harness.set_mode(&chat_id, "full-access").await;
    assert_eq!(harness.state.lock().last_mode.as_deref(), Some("default"));
    assert!(has_config_value(
        &chat.config_options(),
        "mode",
        "full-access"
    ));

    // Permission prompt completes automatically with AllowAlways while full-access is active.
    harness.submit_and_wait(&chat, "permission_only", 1).await;
    let snap = snapshot(&chat).await;
    let reply = assistant_text(&snap);
    assert!(reply.contains("perm=allow_always"), "got reply: {reply}");
    assert!(snap.slots.pending_permissions.is_empty());

    // Switching back to default restores interactive permission prompts.
    harness.set_mode(&chat_id, "default").await;
    harness.submit(&chat_id, "permission_only").await;
    wait_until_phase(&chat, ChatPhase::AwaitingPermission).await;
    let req_id = wait_for_permission(&chat).await;

    harness
        .runtime
        .respond_permission(&chat_id, &req_id, select_permission("allow_once"))
        .await
        .expect("approve permission");

    wait_for_turn_count(&chat, 2).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;
    harness.shutdown().await;
}

#[tokio::test]
async fn acp_forwards_workspace_additional_dirs_when_advertised_and_omits_otherwise() {
    let harness = setup_test_harness(10).await;

    assert_additional_dirs_lifecycle_conformance(
        &harness,
        "Additional Dirs ACP",
        async |_, _| {},
        async |ctx| {
            let expected = vec![ctx.extra_a.clone(), ctx.extra_b.clone()];

            {
                let guard = harness.state.lock();
                assert_eq!(guard.new_session_additional_dirs, vec![expected.clone()]);
                assert_eq!(guard.fork_session_additional_dirs, vec![expected.clone()]);
                assert_eq!(guard.resume_session_additional_dirs, vec![expected]);
            }

            // Omit additional dirs when the ACP agent does not advertise the capability.
            harness.state.lock().supports_additional_dirs = false;
            let _chat_without_cap = harness.create_chat(Some("No Cap ACP"), false).await;

            assert_eq!(
                harness
                    .state
                    .lock()
                    .new_session_additional_dirs
                    .last()
                    .cloned(),
                Some(Vec::new())
            );
        },
    )
    .await;

    harness.shutdown().await;
}

#[tokio::test]
async fn acp_session_info_update_updates_and_locks_title_across_manual_rename() {
    let harness = setup_test_harness(0).await;

    assert_session_title_lock_and_rename_conformance(
        &harness,
        TitleConformanceSpec {
            slash_skip_prompt: None,
            expected_initial_title: "Fix login timeout",
            manual_title: "Pinned Manual Title",
            expected_later_title: Some("Later Harness Title"),
            verify_unlock: true,
            expected_resumed_title: None,
        },
        async |chat| {
            harness
                .submit_and_wait(chat, "title_update:Fix login timeout", 1)
                .await;
        },
        async |_| {},
        async |chat| {
            harness
                .submit_and_wait(chat, "title_update:Later Harness Title", 2)
                .await;
        },
        |_| {},
    )
    .await;

    harness.shutdown().await;
}

#[tokio::test]
async fn acp_driver_lifecycle_conformance() {
    let harness = setup_test_harness(0).await;
    assert_driver_lifecycle_conformance(&harness, "acp").await;
    harness.shutdown().await;
}
