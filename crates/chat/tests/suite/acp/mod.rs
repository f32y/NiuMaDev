mod fake_agent;
mod fork_and_queue;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use nmd_base::id::{ChatId, WorkspaceId};
use nmd_chat::active_chat::ActiveChat;
use nmd_chat::agent_client::QuestionDecision;
use nmd_chat::mcp::post_mcp_loopback_request;
use nmd_chat::runtime::ChatRuntime;
use nmd_protocol::chat::{ChatPhase, ContextUsage, PermissionOptionType, TranscriptItem};
use nmd_storage::html_render_store::HtmlRenderStore;
use nmd_storage::provider::{AntigravityProviderOptions, ProviderConfig, ProviderOptions};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tempfile::TempDir;

use self::fake_agent::{FakeAgentState, InMemoryAcpFactory};
use crate::common::conformance::{
    assert_driver_lifecycle_conformance, assert_slow_cancel_pauses_queue,
};
use crate::common::{
    assistant_text, create_chat_req, fork_chat_req, has_config_value, make_provider,
    resume_chat_req, select_permission, start_runtime_env, submit_and_wait,
    upsert_workspace_additional_dirs, wait_for_slot, wait_for_turn_count, wait_until_phase,
};

struct TestHarness {
    _temp: TempDir,
    runtime: Arc<ChatRuntime>,
    html_renders: Arc<HtmlRenderStore>,
    workspace_id: WorkspaceId,
    workspace_dir: PathBuf,
    provider: ProviderConfig,
    agent_state: Arc<Mutex<FakeAgentState>>,
}

impl TestHarness {
    fn cwd(&self) -> String {
        self.workspace_dir.to_string_lossy().to_string()
    }

    async fn create_chat(
        &self,
        title: Option<&str>,
        allow_html_file_read: bool,
    ) -> Arc<ActiveChat> {
        let mut req = create_chat_req(
            self.workspace_id.clone(),
            self.provider.clone(),
            self.cwd(),
            title,
        );
        req.allow_html_file_read = allow_html_file_read;

        self.runtime.create_chat(req).await.expect("create chat")
    }

    async fn resume_chat(&self, chat_id: ChatId, allow_html_file_read: bool) -> Arc<ActiveChat> {
        let mut req = resume_chat_req(chat_id, self.provider.clone());
        req.allow_html_file_read = allow_html_file_read;
        self.runtime.resume_chat(req).await.expect("resume chat")
    }

    async fn fork_chat(
        &self,
        source_chat_id: ChatId,
        max_seq_inclusive: Option<usize>,
        allow_html_file_read: bool,
    ) -> Arc<ActiveChat> {
        let mut req = fork_chat_req(source_chat_id, self.provider.clone(), max_seq_inclusive);
        req.allow_html_file_read = allow_html_file_read;
        self.runtime.fork_chat(req).await.expect("fork chat")
    }
}

async fn setup_test_harness(coalesce_ms: u64) -> TestHarness {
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

    let env = start_runtime_env(
        "ws-1",
        "Test Workspace",
        None,
        Some(&provider),
        factory,
        coalesce_ms,
    )
    .await;

    TestHarness {
        _temp: env.temp,
        runtime: env.runtime,
        html_renders: env.html_renders,
        workspace_id: env.workspace_id,
        workspace_dir: env.workspace_dir,
        provider,
        agent_state,
    }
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
    submit_and_wait(&harness.runtime, &chat, "stream_and_tools", 1).await;
    let (snap1, _) = chat.attach(None).await;
    let reply1 = assistant_text(&snap1);

    assert!(reply1.contains("tok0 "));
    assert!(reply1.contains("tok24 "));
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
    submit_and_wait(&harness.runtime, &chat, "mcp_roundtrip", 2).await;
    let (snap2, _) = chat.attach(None).await;

    let html_ref = snap2
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::ToolCall(tc) => tc.html_render.clone(),
            _ => None,
        })
        .expect("tool call should carry parsed HtmlRenderRef");
    assert_eq!(html_ref.title, "Sales Chart");
    assert_eq!(html_ref.height, 420);

    let stored_html = harness
        .html_renders
        .get(&html_ref.render_id)
        .expect("html render stored in HtmlRenderStore");
    assert!(stored_html.html.contains("<h1>Sales</h1>"));

    // 3. Mode and config option updates forward cleanly to ACP agent.
    harness
        .runtime
        .set_mode(&chat_id, "plan".to_string())
        .await
        .expect("set_mode");

    harness
        .runtime
        .set_config_option(&chat_id, "thinking".to_string(), "high".to_string())
        .await
        .expect("set_config_option");

    assert_eq!(
        harness.agent_state.lock().last_mode.as_deref(),
        Some("plan")
    );
    assert_eq!(
        harness.agent_state.lock().last_config,
        Some(("thinking".to_string(), "high".to_string()))
    );

    // 4. Hibernate -> verify process released & MCP token revoked -> Resume restores transcript.
    let old_endpoint = harness
        .agent_state
        .lock()
        .mcp_endpoints
        .get(chat.external_chat_id().as_str())
        .cloned()
        .expect("captured mcp endpoint");

    harness.runtime.hibernate_chat(&chat_id).await;

    assert_eq!(chat.phase(), ChatPhase::Idle);
    assert!(!chat.is_live());
    assert!(
        harness.runtime.get_active_chat(&chat_id).is_none(),
        "hibernate_chat must evict ActiveChat from memory"
    );
    assert!(
        harness
            .runtime
            .get_chat(&chat_id)
            .await
            .expect("load hibernated record")
            .expect("record exists")
            .hibernated,
        "hibernate_chat must persist hibernated flag in SQLite"
    );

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

    let resumed = harness.resume_chat(chat_id.clone(), true).await;

    assert!(resumed.is_live());
    assert_eq!(resumed.phase(), ChatPhase::Ready);
    assert_eq!(resumed.attach(None).await.0.items.len(), snap2.items.len());
    assert!(
        !harness
            .runtime
            .get_chat(&chat_id)
            .await
            .expect("load resumed record")
            .expect("record exists")
            .hibernated,
        "resume_chat must clear hibernated flag in SQLite"
    );

    // 5. Fork chat copies transcript prefix into a new persisted chat.
    let forked = harness.fork_chat(chat_id.clone(), Some(2), true).await;
    assert_ne!(forked.chat_id(), chat_id);
    assert_eq!(forked.attach(None).await.0.items.len(), 3);

    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn permission_and_form_elicitation_roundtrip() {
    let harness = setup_test_harness(0).await;
    let chat = harness.create_chat(None, false).await;
    let chat_id = chat.chat_id();

    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "permission_and_question".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .await
        .expect("submit");

    let perm_id = wait_for_slot(&chat, "permission", |slots| {
        let perm = slots.pending_permissions.first()?;
        assert_eq!(slots.phase, ChatPhase::AwaitingPermission);
        assert_eq!(perm.options[0].option_type, PermissionOptionType::AllowOnce);
        Some(perm.permission_request_id.clone())
    })
    .await;

    harness
        .runtime
        .respond_permission(&chat_id, &perm_id, select_permission("allow_once"))
        .await
        .expect("respond permission");

    let question_id = wait_for_slot(&chat, "question", |slots| {
        let q = slots.pending_questions.as_ref()?.first()?;
        assert_eq!(q.questions.len(), 1);
        assert_eq!(q.questions[0].id, "env");
        Some(q.question_request_id.clone())
    })
    .await;

    let answers = BTreeMap::from([("env".to_string(), Value::String("prod".to_string()))]);

    harness
        .runtime
        .respond_question(
            &chat_id,
            &question_id,
            QuestionDecision::Accepted { answers },
        )
        .await
        .expect("respond question");

    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;
    let (snap, _) = chat.attach(None).await;

    assert!(
        snap.items
            .iter()
            .any(|item| matches!(item, TranscriptItem::QuestionAnswer(_)))
    );
    assert_eq!(assistant_text(&snap), "perm=allow_once;env=prod");
    harness.runtime.shutdown().await;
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
    let (snap_done, _) = chat.attach(None).await;
    assert_eq!(snap_done.slots.queue_paused_reason, None);
    assert_eq!(
        snap_done.slots.queued_prompts.as_ref().map(Vec::len),
        Some(0)
    );
    assert!(assistant_text(&snap_done).contains("echo:queued_after_cancel"));

    // Auth errors must move the chat into AuthRequired.
    harness
        .runtime
        .submit_prompt(&chat_id, "auth_error".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit auth error");

    wait_for_turn_count(&chat, 3).await;
    wait_until_phase(&chat, ChatPhase::AuthRequired).await;
    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn acp_client_side_full_access_auto_approves_and_survives_mode_roundtrip() {
    let harness = setup_test_harness(16).await;
    let chat = harness.create_chat(Some("ACP Full Access"), false).await;
    let chat_id = chat.chat_id();

    // First toggle into client-side full-access must not send unknown "full-access" to ACP.
    harness
        .runtime
        .set_mode(&chat_id, "full-access".to_string())
        .await
        .expect("enable full-access");

    assert_eq!(harness.agent_state.lock().last_mode.as_deref(), None);
    assert!(has_config_value(
        &chat.config_options(),
        "mode",
        "full-access"
    ));

    // Switch to plan, then back to full-access: must leave plan via "default" without sending
    // "full-access" to ACP.
    harness
        .runtime
        .set_mode(&chat_id, "plan".to_string())
        .await
        .expect("switch to plan");

    assert_eq!(
        harness.agent_state.lock().last_mode.as_deref(),
        Some("plan")
    );

    harness
        .runtime
        .set_mode(&chat_id, "full-access".to_string())
        .await
        .expect("re-enable full-access after plan");

    assert_eq!(
        harness.agent_state.lock().last_mode.as_deref(),
        Some("default")
    );
    assert!(has_config_value(
        &chat.config_options(),
        "mode",
        "full-access"
    ));

    // Permission prompt completes automatically with AllowAlways while full-access is active.
    submit_and_wait(&harness.runtime, &chat, "permission_only", 1).await;
    let (snap, _) = chat.attach(None).await;
    let reply = assistant_text(&snap);
    assert!(reply.contains("perm=allow_always"), "got reply: {reply}");
    assert!(snap.slots.pending_permissions.is_empty());

    // Switching back to default restores interactive permission prompts.
    harness
        .runtime
        .set_mode(&chat_id, "default".to_string())
        .await
        .expect("return to default mode");

    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "permission_only".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .await
        .expect("submit second permission_only");

    wait_until_phase(&chat, ChatPhase::AwaitingPermission).await;

    let req_id = chat
        .attach(None)
        .await
        .0
        .slots
        .pending_permissions
        .first()
        .expect("pending permission in default mode")
        .permission_request_id
        .clone();

    harness
        .runtime
        .respond_permission(&chat_id, &req_id, select_permission("allow_once"))
        .await
        .expect("approve permission");

    wait_for_turn_count(&chat, 2).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;
    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn acp_forwards_workspace_additional_dirs_when_advertised_and_omits_otherwise() {
    let harness = setup_test_harness(10).await;
    let workspace_root = harness.cwd();
    let extra_a = harness.workspace_dir.join("extra-a");
    let extra_b = harness.workspace_dir.join("extra-b");
    fs::create_dir_all(&extra_a).expect("create extra-a");
    fs::create_dir_all(&extra_b).expect("create extra-b");
    let extra_a_str = extra_a.to_string_lossy().to_string();
    let extra_b_str = extra_b.to_string_lossy().to_string();

    upsert_workspace_additional_dirs(
        &harness.runtime,
        &harness.workspace_id,
        "Test Workspace",
        &workspace_root,
        vec![
            extra_a_str.clone(),
            "   ".to_string(),
            workspace_root.clone(),
            extra_a_str,
            extra_b_str,
        ],
    )
    .await;

    let chat = harness.create_chat(Some("Additional Dirs ACP"), true).await;
    submit_and_wait(&harness.runtime, &chat, "hello", 1).await;

    let _forked = harness.fork_chat(chat.chat_id(), None, true).await;
    let chat_id = chat.chat_id();
    harness.runtime.hibernate_chat(&chat_id).await;
    let _resumed = harness.resume_chat(chat_id, true).await;

    let expected = vec![extra_a, extra_b];

    {
        let guard = harness.agent_state.lock();
        assert_eq!(guard.new_session_additional_dirs, vec![expected.clone()]);
        assert_eq!(guard.fork_session_additional_dirs, vec![expected.clone()]);
        assert_eq!(guard.resume_session_additional_dirs, vec![expected]);
    }

    // When the ACP agent does not advertise sessionCapabilities.additionalDirectories, omit them.
    harness.agent_state.lock().supports_additional_dirs = false;
    let _chat_without_cap = harness.create_chat(Some("No Cap ACP"), false).await;

    assert_eq!(
        harness
            .agent_state
            .lock()
            .new_session_additional_dirs
            .last()
            .cloned(),
        Some(Vec::new())
    );

    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn acp_session_info_update_updates_and_locks_title_across_manual_rename() {
    let harness = setup_test_harness(0).await;
    let chat = harness.create_chat(None, false).await;
    let chat_id = chat.chat_id();
    assert_eq!(chat.attach(None).await.0.slots.title, "");

    submit_and_wait(&harness.runtime, &chat, "title_update:Fix login timeout", 1).await;
    assert_eq!(chat.attach(None).await.0.slots.title, "Fix login timeout");

    let stored1 = harness
        .runtime
        .get_chat(&chat_id)
        .await
        .expect("read chat")
        .expect("stored chat");
    assert_eq!(stored1.title, "Fix login timeout");
    assert_eq!(stored1.custom_title, None);
    assert_eq!(stored1.effective_title(), "Fix login timeout");

    // Manual user rename writes custom_title while preserving the harness title column.
    let renamed = harness
        .runtime
        .rename_chat(&chat_id, Some("Pinned Manual Title"))
        .await
        .expect("manual rename")
        .expect("updated record");
    assert_eq!(renamed.title, "Fix login timeout");
    assert_eq!(renamed.custom_title.as_deref(), Some("Pinned Manual Title"));
    assert_eq!(renamed.effective_title(), "Pinned Manual Title");
    assert_eq!(chat.attach(None).await.0.slots.title, "Pinned Manual Title");

    // Subsequent ACP session_info_update updates `title` without overwriting `custom_title`.
    submit_and_wait(
        &harness.runtime,
        &chat,
        "title_update:Later Harness Title",
        2,
    )
    .await;

    assert_eq!(chat.attach(None).await.0.slots.title, "Pinned Manual Title");

    let stored2 = harness
        .runtime
        .get_chat(&chat_id)
        .await
        .expect("read chat after turn 2")
        .expect("stored chat");
    assert_eq!(stored2.title, "Later Harness Title");
    assert_eq!(stored2.custom_title.as_deref(), Some("Pinned Manual Title"));
    assert_eq!(stored2.effective_title(), "Pinned Manual Title");

    // Clearing custom_title restores the latest harness title immediately.
    let unlocked = harness
        .runtime
        .rename_chat(&chat_id, None)
        .await
        .expect("clear custom title")
        .expect("unlocked record");
    assert_eq!(unlocked.title, "Later Harness Title");
    assert_eq!(unlocked.custom_title, None);
    assert_eq!(unlocked.effective_title(), "Later Harness Title");
    assert_eq!(chat.attach(None).await.0.slots.title, "Later Harness Title");
    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn acp_driver_lifecycle_conformance() {
    let harness = setup_test_harness(0).await;

    assert_driver_lifecycle_conformance(
        &harness.runtime,
        harness.workspace_id,
        harness.provider,
        harness.workspace_dir.to_string_lossy().to_string(),
        "acp",
    )
    .await;

    harness.runtime.shutdown().await;
}
