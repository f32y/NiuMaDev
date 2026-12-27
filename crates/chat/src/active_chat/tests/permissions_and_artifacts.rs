use std::time::Duration;

use nmd_protocol::chat::{
    ArtifactItem, ArtifactType, ConfigSelectOption, MCP_ALLOW_ALWAYS_OPTION_ID,
    MCP_ALLOW_SESSION_OPTION_ID, McpPermissionTarget, NoticeType, PlanStepStatus, TurnOutcome,
    TurnStatusItem,
};
use tokio::sync::Notify;
use tokio::time::sleep;

use super::super::*;
use super::{
    ActiveChatHarness, immediate_reply_client, perm_prompt, plan_step, user_msg_item, wait_phase,
};
use crate::agent_client::{
    ArtifactUpsertData, BoxFuture, ClientSessionPolicy, PermissionDecision, PromptOutcome,
    PromptStopReason, PromptSubmission, TranscriptEvent,
};
use crate::test_support::{ScriptedAgentClient, TestAgentClient, TurnScript};

fn allow_decision() -> PermissionDecision {
    PermissionDecision::Selected {
        option_id: "allow".to_string(),
    }
}

fn turn_status_for(items: &[TranscriptItem], turn: u32) -> &TurnStatusItem {
    items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::TurnStatus(status) if status.turn == turn => Some(status.as_ref()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing turn {turn} status"))
}

#[tokio::test]
async fn client_managed_mcp_permissions_support_session_and_always_allow() {
    let harness = ActiveChatHarness::new("chat-mcp-perm", "ws-mcp-perm", ProviderType::Antigravity)
        .without_seed()
        .with_provider_id("antigravity")
        .with_last_mode("auto");

    let mcp_approvals = Arc::new(Mutex::new(
        harness
            .db
            .read(|db| Ok(McpApprovalStore::load_from_db(db)))
            .await
            .expect("load approvals"),
    ));

    let (events_tx, events_rx) = mpsc::unbounded_channel();

    let opened = harness
        .with_events_rx(events_rx)
        .with_mcp_approvals(Arc::clone(&mcp_approvals))
        .open()
        .await;
    let active = opened.active;
    let db = opened.db;

    let send_perm =
        |req_id: &str, title: &str, target: Option<McpPermissionTarget>, always: bool| {
            let (tx, rx) = oneshot::channel();

            events_tx
                .send(ClientEvent::PermissionRequested {
                    prompt: perm_prompt(req_id, title, target, always),
                    responder: tx,
                })
                .unwrap();

            rx
        };

    // 1. Two concurrent MCP requests for `fastsh` + one non-MCP request.
    let rx1 = send_perm(
        "req-fastsh-1",
        "MCP Tool run",
        McpPermissionTarget::new("fastsh", Some("run".to_string())),
        true,
    );

    let rx2 = send_perm(
        "req-fastsh-2",
        "MCP Tool run_batch",
        McpPermissionTarget::new("fastsh", Some("run_batch".to_string())),
        true,
    );

    let rx_shell = send_perm("req-shell-1", "Run cargo test", None, false);

    active.drain_pending_events().await;

    let pending = active.attach(None).await.0.slots.pending_permissions;

    assert_eq!(pending.len(), 3);
    assert_eq!(
        pending[0]
            .options
            .iter()
            .map(|o| o.option_id.as_str())
            .collect::<Vec<_>>(),
        vec![
            "allow",
            MCP_ALLOW_SESSION_OPTION_ID,
            MCP_ALLOW_ALWAYS_OPTION_ID,
            "deny",
        ]
    );
    assert_eq!(
        pending[2]
            .options
            .iter()
            .map(|o| o.option_id.as_str())
            .collect::<Vec<_>>(),
        vec!["allow", "deny"]
    );

    // 2. Session allow translates to native "allow", drains req-fastsh-2, leaves shell pending.
    active
        .respond_permission(
            "req-fastsh-1",
            PermissionDecision::Selected {
                option_id: MCP_ALLOW_SESSION_OPTION_ID.to_string(),
            },
        )
        .await
        .expect("respond session allow");

    assert_eq!(rx1.await.unwrap(), allow_decision());
    assert_eq!(rx2.await.unwrap(), allow_decision());
    assert!(
        db.read(|db| db.get_mcp_approvals())
            .await
            .unwrap()
            .always_allowed_servers
            .is_empty()
    );

    let remaining = active.attach(None).await.0.slots.pending_permissions;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].permission_request_id, "req-shell-1");

    active
        .respond_permission("req-shell-1", allow_decision())
        .await
        .unwrap();
    assert_eq!(rx_shell.await.unwrap(), allow_decision());

    // 3. Subsequent `fastsh` call (different tool / case) auto-approves immediately.
    let rx3 = send_perm(
        "req-fastsh-3",
        "MCP Tool session",
        McpPermissionTarget::new("FASTSH", Some("session".to_string())),
        true,
    );

    active.drain_pending_events().await;
    assert_eq!(rx3.await.unwrap(), allow_decision());
    assert!(
        active
            .attach(None)
            .await
            .0
            .slots
            .pending_permissions
            .is_empty()
    );

    // 4. Different MCP server (`renderdoc`) prompts; "Always allow" persists to SQLite.
    let rx_rd1 = send_perm(
        "req-rd-1",
        "MCP Tool open_capture",
        McpPermissionTarget::new("renderdoc", Some("open_capture".to_string())),
        true,
    );

    active.drain_pending_events().await;
    assert_eq!(
        active.attach(None).await.0.slots.pending_permissions.len(),
        1
    );

    active
        .respond_permission(
            "req-rd-1",
            PermissionDecision::Selected {
                option_id: MCP_ALLOW_ALWAYS_OPTION_ID.to_string(),
            },
        )
        .await
        .expect("respond always allow");

    assert_eq!(rx_rd1.await.unwrap(), allow_decision());

    db.flush().await.expect("flush coalesced approvals");
    let persisted = db
        .read(|db| db.get_mcp_approvals())
        .await
        .expect("read persisted approvals");
    assert_eq!(persisted.always_allowed_servers.len(), 1);
    assert_eq!(persisted.always_allowed_servers[0].server_name, "renderdoc");

    let rx_rd2 = send_perm(
        "req-rd-2",
        "MCP Tool pick_pixel",
        McpPermissionTarget::new("renderdoc", Some("pick_pixel".to_string())),
        true,
    );

    active.drain_pending_events().await;
    assert_eq!(rx_rd2.await.unwrap(), allow_decision());

    // 5. Revoking restores prompting immediately.
    assert!(mcp_approvals.lock().revoke_always_allow("renderdoc"));
    active.revoke_session_mcp_server("renderdoc");

    let _rx_rd3 = send_perm(
        "req-rd-3",
        "MCP Tool pick_pixel",
        McpPermissionTarget::new("renderdoc", Some("pick_pixel".to_string())),
        true,
    );

    active.drain_pending_events().await;
    assert_eq!(
        active.attach(None).await.0.slots.pending_permissions.len(),
        1
    );
    active.close().await;
}

#[tokio::test]
async fn antigravity_auto_allow_mcp_in_auto_mode_respects_mode_and_live_toggle() {
    let (events_tx, events_rx) = mpsc::unbounded_channel();

    let initial_slots = ViewSlots {
        phase: ChatPhase::Ready,
        config_options: vec![ChatConfigOption::select(
            "mode",
            "Mode",
            "auto",
            vec![
                ConfigSelectOption::new("auto", "Auto"),
                ConfigSelectOption::new("ask", "Ask"),
            ],
        )],
        ..ViewSlots::default()
    };

    let opened = ActiveChatHarness::new(
        "chat-agy-auto-mcp",
        "ws-agy-auto-mcp",
        ProviderType::Antigravity,
    )
    .with_session_policy(ClientSessionPolicy {
        auto_allows_mcp_in_auto_mode: true,
        ..ClientSessionPolicy::default()
    })
    .without_seed()
    .with_provider_id("antigravity")
    .with_last_mode("auto")
    .with_initial_slots(initial_slots)
    .with_events_rx(events_rx)
    .open()
    .await;
    let active = opened.active;

    let send_mcp = |req_id: &str, server: &str| {
        let (tx, rx) = oneshot::channel();

        events_tx
            .send(ClientEvent::PermissionRequested {
                prompt: perm_prompt(
                    req_id,
                    &format!("MCP Tool {server}"),
                    McpPermissionTarget::new(server, Some("run".to_string())),
                    false,
                ),
                responder: tx,
            })
            .unwrap();

        rx
    };

    let send_shell = |req_id: &str| {
        let (tx, rx) = oneshot::channel();

        events_tx
            .send(ClientEvent::PermissionRequested {
                prompt: perm_prompt(req_id, "Run cargo test", None, false),
                responder: tx,
            })
            .unwrap();

        rx
    };

    // 1. Default OFF: MCP + shell both prompt in Auto mode.
    let rx_mcp1 = send_mcp("mcp-1", "fastsh");
    let rx_shell1 = send_shell("shell-1");
    active.drain_pending_events().await;
    assert_eq!(
        active.attach(None).await.0.slots.pending_permissions.len(),
        2
    );

    // 2. Toggle ON live: queued MCP prompt is auto-approved immediately, shell stays pending.
    active.set_auto_allow_mcp_in_auto_mode(true);
    assert_eq!(rx_mcp1.await.unwrap(), allow_decision());
    let pending = active.attach(None).await.0.slots.pending_permissions;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].permission_request_id, "shell-1");

    active
        .respond_permission("shell-1", allow_decision())
        .await
        .unwrap();
    assert_eq!(rx_shell1.await.unwrap(), allow_decision());

    // 3. Any other MCP server auto-approves in Auto mode, while non-MCP shell still prompts.
    let rx_mcp2 = send_mcp("mcp-2", "renderdoc");
    let _rx_shell2 = send_shell("shell-2");
    active.drain_pending_events().await;
    assert_eq!(rx_mcp2.await.unwrap(), allow_decision());
    let pending = active.attach(None).await.0.slots.pending_permissions;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].permission_request_id, "shell-2");

    // 4. Switch out of Auto mode (to "ask"): MCP prompts again even while toggle is ON.
    events_tx
        .send(ClientEvent::ModeChanged {
            mode_id: "ask".to_string(),
        })
        .unwrap();

    let _rx_mcp3 = send_mcp("mcp-3", "fastsh");
    active.drain_pending_events().await;
    let pending = active.attach(None).await.0.slots.pending_permissions;
    assert_eq!(pending.len(), 2);
    assert!(pending.iter().any(|p| p.permission_request_id == "mcp-3"));

    // 5. Switch back to Auto mode, then toggle OFF: MCP prompts again.
    events_tx
        .send(ClientEvent::ModeChanged {
            mode_id: "auto".to_string(),
        })
        .unwrap();

    active.drain_pending_events().await;
    active.set_auto_allow_mcp_in_auto_mode(false);
    let _rx_mcp4 = send_mcp("mcp-4", "fastsh");
    active.drain_pending_events().await;

    assert!(
        active
            .attach(None)
            .await
            .0
            .slots
            .pending_permissions
            .iter()
            .any(|p| p.permission_request_id == "mcp-4")
    );

    active.close().await;
}

#[tokio::test]
async fn context_compacted_client_event_emits_deduplicated_notice() {
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let opened = ActiveChatHarness::new("chat-compacted", "ws-cmp", ProviderType::Claude)
        .with_events_rx(events_rx)
        .open()
        .await;
    let active = opened.active;

    for ev in [
        ClientEvent::main_transcript(TranscriptEvent::AssistantTextDelta(
            "Before compaction".to_string(),
        )),
        ClientEvent::ContextCompacted { message: None },
        ClientEvent::ContextCompacted {
            message: Some("Duplicate".to_string()),
        },
        ClientEvent::main_transcript(TranscriptEvent::AssistantTextDelta(
            "After compaction".to_string(),
        )),
        ClientEvent::ContextCompacted { message: None },
    ] {
        let _ = events_tx.send(ev);
    }

    active.drain_pending_events().await;
    let (snapshot, _) = active.attach(None).await;

    let compacted_count = snapshot
        .items
        .iter()
        .filter(|item| {
            matches!(
                item,
                TranscriptItem::Notice(notice)
                    if notice.notice_type == NoticeType::ContextCompacted
            )
        })
        .count();

    assert_eq!(compacted_count, 2);
    assert!(matches!(
        &snapshot.items[0],
        TranscriptItem::AssistantMessage(msg) if msg.text == "Before compaction" && !msg.streaming
    ));
    assert!(matches!(
        &snapshot.items[1],
        TranscriptItem::Notice(notice)
            if notice.notice_type == NoticeType::ContextCompacted
                && notice.message == "Conversation compacted"
    ));
    assert!(matches!(
        &snapshot.items[2],
        TranscriptItem::AssistantMessage(msg) if msg.text == "After compaction" && !msg.streaming
    ));
    assert!(matches!(
        &snapshot.items[3],
        TranscriptItem::Notice(notice)
            if notice.notice_type == NoticeType::ContextCompacted
    ));
}

#[tokio::test]
async fn continuing_conversation_dismisses_pending_artifact_review_while_explicit_approval_is_preserved()
 {
    let (client, events_rx, handle) = immediate_reply_client();
    let opened = ActiveChatHarness::new("chat-art-review", "ws-art", ProviderType::Antigravity)
        .with_client(client, events_rx)
        .open()
        .await;
    let active = opened.active;

    let plan_event = |id: &str, summary: &str| {
        ClientEvent::ArtifactUpserted(ArtifactUpsertData {
            artifact_id: id.to_string(),
            artifact_type: ArtifactType::Plan,
            title: "implementation_plan.md".to_string(),
            summary: Some(summary.to_string()),
            path: Some("implementation_plan.md".to_string()),
            request_feedback: true,
            status: ArtifactStatus::AwaitingReview,
        })
    };

    handle.emit(plan_event("plan-1", "Initial plan"));
    active.drain_pending_events().await;

    assert_eq!(
        active
            .attach(None)
            .await
            .0
            .slots
            .latest_plan_artifact
            .as_ref()
            .map(|art| art.status),
        Some(ArtifactStatus::AwaitingReview)
    );

    active
        .submit_prompt("Change step 2 instead".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit follow-up");
    wait_phase(&active, ChatPhase::Ready).await;

    let (snap_after_continue, _) = active.attach(None).await;

    assert_eq!(
        snap_after_continue
            .slots
            .latest_plan_artifact
            .as_ref()
            .map(|art| art.status),
        Some(ArtifactStatus::Dismissed)
    );
    assert!(snap_after_continue.items.iter().any(|item| matches!(
        item,
        TranscriptItem::Artifact(art)
            if art.artifact_id == "plan-1" && art.status == ArtifactStatus::Dismissed
    )));

    handle.emit(plan_event("plan-2", "Revised plan"));
    active.drain_pending_events().await;

    assert!(
        active
            .set_artifact_status("plan-2", ArtifactStatus::Approved)
            .await
    );

    active
        .submit_prompt(
            "Proceed with implementation_plan.md".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .await
        .expect("submit proceed");

    wait_phase(&active, ChatPhase::Ready).await;

    assert_eq!(
        active
            .attach(None)
            .await
            .0
            .slots
            .latest_plan_artifact
            .as_ref()
            .map(|art| (art.artifact_id.as_str(), art.status)),
        Some(("plan-2", ArtifactStatus::Approved))
    );
}

#[test]
fn dismiss_superseded_artifact_reviews_uses_turn_order() {
    let artifact = |id: &str, turn: u32, art_id: &str, title: &str, ts: u64| {
        TranscriptItem::Artifact(Box::new(ArtifactItem {
            id: TranscriptItemId::from(id),
            turn,
            artifact_id: art_id.to_string(),
            artifact_type: ArtifactType::Plan,
            title: title.to_string(),
            summary: None,
            path: Some(title.to_string()),
            request_feedback: true,
            status: ArtifactStatus::AwaitingReview,
            created_at_ms: ts,
        }))
    };

    let mut items = vec![
        user_msg_item("u1", 1, "Draft a plan", 1),
        artifact("artifact-old", 1, "old-plan", "old.md", 2),
        artifact(
            "artifact-updated-in-place",
            2,
            "latest-plan",
            "latest.md",
            4,
        ),
        user_msg_item("u2", 2, "Revise it", 3),
    ];
    dismiss_superseded_artifact_reviews(&mut items);

    assert!(matches!(
        &items[1],
        TranscriptItem::Artifact(art) if art.status == ArtifactStatus::Dismissed
    ));
    assert!(matches!(
        &items[2],
        TranscriptItem::Artifact(art) if art.status == ArtifactStatus::AwaitingReview
    ));
}

#[tokio::test]
async fn turn_status_persists_completed_plan_and_clears_slot_on_next_turn() {
    let (scripted, events_rx, _handle) = ScriptedAgentClient::builder()
        .on_next_turn(TurnScript::EmitAndFinish(
            vec![
                ClientEvent::PlanUpdated(vec![
                    plan_step("Inspect layout", PlanStepStatus::Completed),
                    plan_step("Render chip", PlanStepStatus::Completed),
                ]),
                ClientEvent::main_transcript(TranscriptEvent::AssistantTextDelta(
                    "Reply 1".to_string(),
                )),
            ],
            PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            },
        ))
        .on_next_turn(TurnScript::Reply("Reply 2".to_string()))
        .build();

    let opened = ActiveChatHarness::new("chat-plan-turn", "ws-plan", ProviderType::Antigravity)
        .with_client(Arc::new(scripted), events_rx)
        .open()
        .await;
    let active = opened.active;

    active
        .submit_prompt("Turn 1".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit turn 1");
    wait_phase(&active, ChatPhase::Ready).await;

    let (snap1, _) = active.attach(None).await;
    assert_eq!(snap1.slots.plan.len(), 2);
    assert_eq!(
        turn_status_for(&snap1.items, 1).plan.as_ref().map(Vec::len),
        Some(2),
        "Turn 1 TurnStatusItem must snapshot completed plan steps"
    );

    active
        .submit_prompt("Turn 2".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit turn 2");
    wait_phase(&active, ChatPhase::Ready).await;

    let (snap2, _) = active.attach(None).await;
    assert!(
        snap2.slots.plan.is_empty(),
        "starting Turn 2 without a new plan must clear slots.plan"
    );
    assert_eq!(
        turn_status_for(&snap2.items, 1).plan.as_ref().map(Vec::len),
        Some(2)
    );
    assert!(turn_status_for(&snap2.items, 2).plan.is_none());
}

#[tokio::test]
async fn completed_turn_promotes_trailing_in_progress_plan_step_in_slot_and_snapshot() {
    let (scripted, events_rx, _handle) = ScriptedAgentClient::builder()
        .on_next_turn(TurnScript::EmitAndFinish(
            vec![
                ClientEvent::PlanUpdated(vec![
                    plan_step("Rename worker", PlanStepStatus::Completed),
                    plan_step("Fix CI token permissions", PlanStepStatus::InProgress),
                ]),
                ClientEvent::main_transcript(TranscriptEvent::AssistantTextDelta(
                    "All done.".to_string(),
                )),
            ],
            PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            },
        ))
        .on_next_turn(TurnScript::EmitAndFinish(
            vec![
                ClientEvent::PlanUpdated(vec![
                    plan_step("Step 1", PlanStepStatus::Completed),
                    plan_step("Step 2", PlanStepStatus::InProgress),
                    plan_step("Step 3", PlanStepStatus::Pending),
                ]),
                ClientEvent::main_transcript(TranscriptEvent::AssistantTextDelta(
                    "Need confirmation before step 3.".to_string(),
                )),
            ],
            PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            },
        ))
        .on_next_turn(TurnScript::EmitAndFinish(
            vec![ClientEvent::PlanUpdated(vec![
                plan_step("Step A", PlanStepStatus::Completed),
                plan_step("Step B", PlanStepStatus::InProgress),
            ])],
            PromptOutcome {
                stop_reason: PromptStopReason::Cancelled,
                usage: None,
            },
        ))
        .build();

    let opened = ActiveChatHarness::new(
        "chat-plan-trailing-settle",
        "ws-plan-trailing",
        ProviderType::Antigravity,
    )
    .with_client(Arc::new(scripted), events_rx)
    .open()
    .await;
    let active = opened.active;

    // Turn 1: completed with trailing InProgress and no Pending -> promoted to Completed.
    active
        .submit_prompt("Turn 1".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit turn 1");
    wait_phase(&active, ChatPhase::Ready).await;

    let (snap1, _) = active.attach(None).await;

    assert!(
        snap1
            .slots
            .plan
            .iter()
            .all(|step| step.status == PlanStepStatus::Completed),
        "slots.plan must promote trailing InProgress steps on normal completion"
    );
    assert!(
        turn_status_for(&snap1.items, 1)
            .plan
            .as_ref()
            .expect("turn 1 plan")
            .iter()
            .all(|step| step.status == PlanStepStatus::Completed),
        "TurnStatusItem.plan must snapshot all steps as Completed"
    );

    // Turn 2: completed with a remaining Pending step -> InProgress stays untouched.
    active
        .submit_prompt("Turn 2".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit turn 2");
    wait_phase(&active, ChatPhase::Ready).await;

    let turn2_plan = turn_status_for(&active.attach(None).await.0.items, 2)
        .plan
        .as_ref()
        .expect("turn 2 plan")
        .clone();
    assert_eq!(turn2_plan[1].status, PlanStepStatus::InProgress);
    assert_eq!(turn2_plan[2].status, PlanStepStatus::Pending);

    // Turn 3: cancelled with trailing InProgress -> InProgress stays untouched.
    active
        .submit_prompt("Turn 3".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit turn 3");
    wait_phase(&active, ChatPhase::Ready).await;
    let snap3 = active.attach(None).await.0;
    let turn3_status = turn_status_for(&snap3.items, 3);
    assert_eq!(turn3_status.status, TurnOutcome::Cancelled);
    assert_eq!(
        turn3_status.plan.as_ref().expect("turn 3 plan")[1].status,
        PlanStepStatus::InProgress
    );
}

#[tokio::test]
async fn sync_provider_updates_identity_and_model_switch_serializes_before_turn() {
    struct DelayedModelClient {
        active_model: Arc<Mutex<String>>,
        prompt_models_seen: Arc<Mutex<Vec<String>>>,
        model_switch_release: Arc<Notify>,
        model_switch_entered: Arc<Notify>,
    }

    impl TestAgentClient for DelayedModelClient {
        fn send_prompt(
            &self,
            _id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let model_now = self.active_model.lock().clone();
            self.prompt_models_seen.lock().push(model_now);

            Box::pin(async {
                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }

        fn set_config_option(
            &self,
            _id: ExternalChatId,
            config_id: String,
            value: String,
        ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, ChatError>> {
            let active_model = Arc::clone(&self.active_model);
            let release = Arc::clone(&self.model_switch_release);
            let entered = Arc::clone(&self.model_switch_entered);

            Box::pin(async move {
                if config_id == "model" {
                    entered.notify_one();
                    release.notified().await;
                    *active_model.lock() = value;
                }

                Ok(vec![ChatConfigOption::select(
                    "model",
                    "Model",
                    active_model.lock().clone(),
                    vec![
                        ConfigSelectOption::new("old-model", "Old Model"),
                        ConfigSelectOption::new("new-model", "New Model"),
                    ],
                )])
            })
        }
    }

    let memory = Arc::new(Mutex::new(ModelThoughtLevelMemory::new()));

    let opened =
        ActiveChatHarness::new("chat-sync-test", "ws-sync-test", ProviderType::Antigravity)
            .with_initial_slots(ViewSlots::default())
            .with_thought_level_memory(Arc::clone(&memory))
            .open()
            .await;
    let active = opened.active;

    // Switch provider on dormant chat before attaching Codex client.
    active.sync_provider(
        ProviderId::from("codex-custom"),
        ProviderType::Codex,
        Some(Arc::clone(&memory)),
    );

    active.drain_pending_events().await;

    assert_eq!(active.provider_id().as_str(), "codex-custom");
    assert_eq!(active.provider_kind(), ProviderType::Codex);

    let active_model = Arc::new(Mutex::new("old-model".to_string()));
    let prompt_models_seen = Arc::new(Mutex::new(Vec::new()));
    let model_switch_release = Arc::new(Notify::new());
    let model_switch_entered = Arc::new(Notify::new());
    let (_events_tx, events_rx) = mpsc::unbounded_channel();

    let client: SharedAgentClient = Arc::new(DelayedModelClient {
        active_model: Arc::clone(&active_model),
        prompt_models_seen: Arc::clone(&prompt_models_seen),
        model_switch_release: Arc::clone(&model_switch_release),
        model_switch_entered: Arc::clone(&model_switch_entered),
    });

    active
        .attach_client(
            ExternalChatId::from("ext-sync"),
            ClientCapabilities::default(),
            client,
            events_rx,
        )
        .await;

    // Start a slow model switch and immediately submit a prompt before it finishes.
    let active_for_switch = Arc::clone(&active);

    let switch_task = tokio::spawn(async move {
        active_for_switch
            .set_config_option("model".to_string(), "new-model".to_string())
            .await
            .expect("switch model");
    });

    model_switch_entered.notified().await;

    active
        .submit_prompt(
            "Hello after model switch".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .await
        .expect("submit prompt");

    sleep(Duration::from_millis(20)).await;
    assert!(
        prompt_models_seen.lock().is_empty(),
        "turn must wait for in-flight model switch instead of sending with old model"
    );
    model_switch_release.notify_one();
    switch_task.await.expect("switch task done");

    for _ in 0..50 {
        if !prompt_models_seen.lock().is_empty() && active.phase() == ChatPhase::Ready {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(
        prompt_models_seen.lock().as_slice(),
        &["new-model".to_string()],
        "prompt sent immediately after switching model must execute with new-model"
    );
}

#[tokio::test]
async fn set_config_option_mode_full_access_matches_set_mode_on_acp_without_native_full_access() {
    let initial_mode = ChatConfigOption::select(
        "mode",
        "Mode",
        "plan",
        vec![
            ConfigSelectOption::new("plan", "Plan"),
            ConfigSelectOption::new("default", "Default"),
            ConfigSelectOption::new("auto", "Auto"),
        ],
    );

    let (scripted, events_rx, handle) = ScriptedAgentClient::builder().build();

    let opened = ActiveChatHarness::new("chat-acp-mode", "ws-acp-mode", ProviderType::Acp)
        .with_session_policy(ClientSessionPolicy {
            supports_client_side_full_access_overlay: true,
            ..ClientSessionPolicy::default()
        })
        .with_initial_slots(ViewSlots {
            phase: ChatPhase::Ready,
            config_options: vec![initial_mode],
            ..ViewSlots::default()
        })
        .with_client(Arc::new(scripted), events_rx)
        .open()
        .await;
    let active = opened.active;

    // Switching mode through `set_config_option("mode", "full-access")` must route through the
    // single SetMode transition: leave `plan` mode via `set_mode("auto")` and enable client-side
    // full-access without invoking `set_config_option` on the agent client.
    active
        .set_config_option("mode".to_string(), "full-access".to_string())
        .await
        .expect("set_config_option mode full-access");

    assert_eq!(handle.recorded_modes(), vec!["auto".to_string()]);
    assert!(handle.recorded_config_calls().is_empty());

    let mode_opt = active
        .config_options()
        .into_iter()
        .find(|opt| opt.is_mode())
        .expect("mode config option");
    assert_eq!(mode_opt.current_value, "full-access");
    assert!(
        mode_opt
            .options
            .iter()
            .any(|choice| choice.value == "full-access" && choice.is_elevated_permission)
    );

    let (full_access_active, last_mode_id) = active
        .with_supervisor_for_test(|sup| {
            (
                sup.config.full_access_active,
                sup.config.last_mode_id.clone(),
            )
        })
        .await;
    assert!(full_access_active);
    assert_eq!(last_mode_id.as_deref(), Some("full-access"));

    let chat_id = ChatId::from("chat-acp-mode");

    let stored_mode = opened
        .db
        .read(move |db| Ok(db.get_chat(&chat_id)?.and_then(|c| c.last_mode_id)))
        .await
        .expect("read persisted mode");
    assert_eq!(stored_mode.as_deref(), Some("full-access"));

    // Permission requests are auto-approved while client-side full-access is active.
    let (perm_tx, perm_rx) = oneshot::channel();
    handle.emit(ClientEvent::PermissionRequested {
        prompt: perm_prompt("perm-acp-fa", "Run tool", None, true),
        responder: perm_tx,
    });
    active.drain_pending_events().await;

    assert_eq!(
        perm_rx.await.expect("auto approved"),
        PermissionDecision::Selected {
            option_id: "driver_always".to_string(),
        }
    );

    // Non-plan ModeChanged from the provider preserves the client-side full-access overlay.
    handle.emit(ClientEvent::ModeChanged {
        mode_id: "default".to_string(),
    });
    active.drain_pending_events().await;

    assert_eq!(
        active
            .config_options()
            .into_iter()
            .find(|opt| opt.is_mode())
            .map(|opt| opt.current_value),
        Some("full-access".to_string())
    );

    // Entering plan mode from the provider disables client-side full-access via the shared overlay.
    handle.emit(ClientEvent::ModeChanged {
        mode_id: "plan".to_string(),
    });
    active.drain_pending_events().await;

    assert_eq!(
        active
            .config_options()
            .into_iter()
            .find(|opt| opt.is_mode())
            .map(|opt| opt.current_value),
        Some("plan".to_string())
    );

    let still_full_access = active
        .with_supervisor_for_test(|sup| sup.config.full_access_active)
        .await;
    assert!(!still_full_access);

    active.close().await;
}
