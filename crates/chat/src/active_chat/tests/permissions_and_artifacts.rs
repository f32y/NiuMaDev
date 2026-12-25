use std::time::Duration;

use nmd_protocol::chat::{
    ChatBackendMeta, ConfigSelectOption, MCP_ALLOW_ALWAYS_OPTION_ID, MCP_ALLOW_SESSION_OPTION_ID,
    PermissionOptionType, PlanStepStatus,
};
use nmd_protocol::workspace::{ChatLifecycle, ChatType, WorkspaceType};
use nmd_storage::records::WorkspaceConfig;
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::time::sleep;

use super::super::*;
use super::ImmediateReplyClient;
use crate::agent_client::{ArtifactUpsertData, BoxFuture};
use crate::test_support::TestAgentClient;

#[tokio::test]
async fn client_managed_mcp_permissions_support_session_and_always_allow() {
    use nmd_base::id::ToolCallId;
    use nmd_protocol::chat::{McpPermissionTarget, PermissionOption, ToolCallType};

    let dir = tempfile::tempdir().expect("tempdir");

    let db = Database::open_in_memory().expect("in-memory sqlite");

    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));

    let mcp_approvals = Arc::new(Mutex::new(
        db.read(|db| Ok(McpApprovalStore::load_from_db(db)))
            .await
            .expect("load approvals"),
    ));

    let (events_tx, events_rx) = mpsc::unbounded_channel();

    let record = ChatRecord {
        chat_id: ChatId::from("chat-mcp-perm"),
        workspace_id: WorkspaceId::from("ws-mcp-perm"),
        provider_id: Some(ProviderId::from("antigravity")),
        provider_type: ProviderType::Antigravity,
        cwd: dir.path().to_string_lossy().to_string(),
        external_chat_id: ExternalChatId::from("ext-mcp-perm"),
        title: "MCP Review".to_string(),
        custom_title: None,
        lifecycle: ChatLifecycle::Open,
        hibernated: false,
        pinned: false,
        chat_type: ChatType::Main,
        parent_chat_id: None,
        forked_from_turn: None,
        forked_from_item_id: None,
        tab_order: 0,
        last_mode_id: Some("auto".to_string()),
        last_model_id: None,
        last_thought_level: None,
        pending_handoff_text: None,
        usage: None,
        plan: Vec::new(),
        backend_meta: ChatBackendMeta::default(),
        created_at_ms: 1,
        updated_at_ms: 1,
        last_activity_at_ms: None,
        archived_at_ms: None,
    };

    let active = ActiveChat::open(ActiveChatInit {
        record,
        initial_items: Vec::new(),
        initial_slots: ViewSlots {
            phase: ChatPhase::Ready,
            ..ViewSlots::default()
        },
        capabilities: ClientCapabilities::default(),
        client: None,
        events_rx: Some(events_rx),
        publisher_config: ViewPublisherConfig::default(),
        db: db.clone(),
        blobs,
        thought_level_memory: None,
        mcp_approvals: Some(Arc::clone(&mcp_approvals)),
        auto_allow_mcp_in_auto_mode: false,
        prompt_injector: None,
    })
    .await;

    let make_mcp_prompt = |req_id: &str, server: &str, tool: &str| PermissionPrompt {
        permission_request_id: req_id.to_string(),
        tool_call_id: ToolCallId::from(format!("tc-{req_id}")),
        title: format!("MCP Tool {tool}"),
        tool_type: ToolCallType::Execute,
        is_question: false,
        raw_input_preview: None,
        options: vec![
            PermissionOption {
                option_id: "allow".to_string(),
                name: "Allow".to_string(),
                option_type: PermissionOptionType::AllowOnce,
                warning: None,
            },
            PermissionOption {
                option_id: "driver_always".to_string(),
                name: "Driver Always".to_string(),
                option_type: PermissionOptionType::AllowAlways,
                warning: None,
            },
            PermissionOption {
                option_id: "deny".to_string(),
                name: "Deny".to_string(),
                option_type: PermissionOptionType::RejectOnce,
                warning: None,
            },
        ],
        subagent_id: None,
        subagent_label: None,
        mcp_target: McpPermissionTarget::new(server, Some(tool.to_string())),
    };

    // 1. Two concurrent MCP requests for `fastsh` + one non-MCP request.
    let (tx1, rx1) = oneshot::channel();
    let (tx2, rx2) = oneshot::channel();
    let (tx_shell, rx_shell) = oneshot::channel();

    events_tx
        .send(ClientEvent::PermissionRequested {
            prompt: make_mcp_prompt("req-fastsh-1", "fastsh", "run"),
            responder: tx1,
        })
        .unwrap();

    events_tx
        .send(ClientEvent::PermissionRequested {
            prompt: make_mcp_prompt("req-fastsh-2", "fastsh", "run_batch"),
            responder: tx2,
        })
        .unwrap();

    events_tx
        .send(ClientEvent::PermissionRequested {
            prompt: PermissionPrompt {
                permission_request_id: "req-shell-1".to_string(),
                tool_call_id: ToolCallId::from("tc-shell-1"),
                title: "Run cargo test".to_string(),
                tool_type: ToolCallType::Execute,
                is_question: false,
                raw_input_preview: None,
                options: vec![
                    PermissionOption {
                        option_id: "allow".to_string(),
                        name: "Allow".to_string(),
                        option_type: PermissionOptionType::AllowOnce,
                        warning: None,
                    },
                    PermissionOption {
                        option_id: "deny".to_string(),
                        name: "Deny".to_string(),
                        option_type: PermissionOptionType::RejectOnce,
                        warning: None,
                    },
                ],
                subagent_id: None,
                subagent_label: None,
                mcp_target: None,
            },
            responder: tx_shell,
        })
        .unwrap();

    active.drain_pending_events().await;
    let pending = active.attach(None).0.slots.pending_permissions;
    assert_eq!(pending.len(), 3);

    let fastsh_opt_ids: Vec<&str> = pending[0]
        .options
        .iter()
        .map(|o| o.option_id.as_str())
        .collect();

    assert_eq!(
        fastsh_opt_ids,
        vec![
            "allow",
            MCP_ALLOW_SESSION_OPTION_ID,
            MCP_ALLOW_ALWAYS_OPTION_ID,
            "deny",
        ]
    );

    let shell_opt_ids: Vec<&str> = pending[2]
        .options
        .iter()
        .map(|o| o.option_id.as_str())
        .collect();
    assert_eq!(shell_opt_ids, vec!["allow", "deny"]);

    // 2. Choose "Allow in this session" on req-fastsh-1 -> translates to native "allow",
    //    drains queued req-fastsh-2, leaves req-shell-1 pending, does NOT persist to SQLite.
    active
        .respond_permission(
            "req-fastsh-1",
            PermissionDecision::Selected {
                option_id: MCP_ALLOW_SESSION_OPTION_ID.to_string(),
            },
        )
        .expect("respond session allow");

    assert_eq!(
        rx1.await.unwrap(),
        PermissionDecision::Selected {
            option_id: "allow".to_string()
        }
    );
    assert_eq!(
        rx2.await.unwrap(),
        PermissionDecision::Selected {
            option_id: "allow".to_string()
        }
    );
    assert!(
        db.read(|db| db.get_mcp_approvals())
            .await
            .unwrap()
            .always_allowed_servers
            .is_empty()
    );

    let remaining = active.attach(None).0.slots.pending_permissions;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].permission_request_id, "req-shell-1");

    // Resolve shell request normally.
    active
        .respond_permission(
            "req-shell-1",
            PermissionDecision::Selected {
                option_id: "allow".to_string(),
            },
        )
        .unwrap();

    assert_eq!(
        rx_shell.await.unwrap(),
        PermissionDecision::Selected {
            option_id: "allow".to_string()
        }
    );

    // 3. Subsequent `fastsh` call (even different tool / different case) auto-approves immediately.
    let (tx3, rx3) = oneshot::channel();

    events_tx
        .send(ClientEvent::PermissionRequested {
            prompt: make_mcp_prompt("req-fastsh-3", "FASTSH", "session"),
            responder: tx3,
        })
        .unwrap();

    active.drain_pending_events().await;

    assert_eq!(
        rx3.await.unwrap(),
        PermissionDecision::Selected {
            option_id: "allow".to_string()
        }
    );
    assert!(active.attach(None).0.slots.pending_permissions.is_empty());

    // 4. Different MCP server (`renderdoc`) still prompts; choosing "Always allow" persists to SQLite.
    let (tx_rd1, rx_rd1) = oneshot::channel();

    events_tx
        .send(ClientEvent::PermissionRequested {
            prompt: make_mcp_prompt("req-rd-1", "renderdoc", "open_capture"),
            responder: tx_rd1,
        })
        .unwrap();

    active.drain_pending_events().await;
    assert_eq!(active.attach(None).0.slots.pending_permissions.len(), 1);

    active
        .respond_permission(
            "req-rd-1",
            PermissionDecision::Selected {
                option_id: MCP_ALLOW_ALWAYS_OPTION_ID.to_string(),
            },
        )
        .expect("respond always allow");

    assert_eq!(
        rx_rd1.await.unwrap(),
        PermissionDecision::Selected {
            option_id: "allow".to_string()
        }
    );

    db.flush().await.expect("flush coalesced approvals");
    let persisted = db
        .read(|db| db.get_mcp_approvals())
        .await
        .expect("read persisted approvals");
    assert_eq!(persisted.always_allowed_servers.len(), 1);
    assert_eq!(persisted.always_allowed_servers[0].server_name, "renderdoc");

    // Next `renderdoc` call auto-approves immediately.
    let (tx_rd2, rx_rd2) = oneshot::channel();

    events_tx
        .send(ClientEvent::PermissionRequested {
            prompt: make_mcp_prompt("req-rd-2", "renderdoc", "pick_pixel"),
            responder: tx_rd2,
        })
        .unwrap();

    active.drain_pending_events().await;

    assert_eq!(
        rx_rd2.await.unwrap(),
        PermissionDecision::Selected {
            option_id: "allow".to_string()
        }
    );

    // 5. Revoking restores prompting immediately.
    assert!(mcp_approvals.lock().revoke_always_allow("renderdoc"));
    active.revoke_session_mcp_server("renderdoc");
    let (tx_rd3, _rx_rd3) = oneshot::channel();

    events_tx
        .send(ClientEvent::PermissionRequested {
            prompt: make_mcp_prompt("req-rd-3", "renderdoc", "pick_pixel"),
            responder: tx_rd3,
        })
        .unwrap();

    active.drain_pending_events().await;
    assert_eq!(active.attach(None).0.slots.pending_permissions.len(), 1);
    active.close().await;
}

#[tokio::test]
async fn antigravity_auto_allow_mcp_in_auto_mode_respects_mode_and_live_toggle() {
    use nmd_base::id::ToolCallId;
    use nmd_protocol::chat::{
        ConfigSelectOption, McpPermissionTarget, PermissionOption, ToolCallType,
    };

    let dir = tempfile::tempdir().expect("tempdir");

    let db = Database::open_in_memory().expect("in-memory sqlite");

    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
    let (events_tx, events_rx) = mpsc::unbounded_channel();

    let record = ChatRecord {
        chat_id: ChatId::from("chat-agy-auto-mcp"),
        workspace_id: WorkspaceId::from("ws-agy-auto-mcp"),
        provider_id: Some(ProviderId::from("antigravity")),
        provider_type: ProviderType::Antigravity,
        cwd: dir.path().to_string_lossy().to_string(),
        external_chat_id: ExternalChatId::from("ext-agy-auto-mcp"),
        title: "Antigravity Auto MCP".to_string(),
        custom_title: None,
        lifecycle: ChatLifecycle::Open,
        hibernated: false,
        pinned: false,
        chat_type: ChatType::Main,
        parent_chat_id: None,
        forked_from_turn: None,
        forked_from_item_id: None,
        tab_order: 0,
        last_mode_id: Some("auto".to_string()),
        last_model_id: None,
        last_thought_level: None,
        pending_handoff_text: None,
        usage: None,
        plan: Vec::new(),
        backend_meta: ChatBackendMeta::default(),
        created_at_ms: 1,
        updated_at_ms: 1,
        last_activity_at_ms: None,
        archived_at_ms: None,
    };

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

    let active = ActiveChat::open(ActiveChatInit {
        record,
        initial_items: Vec::new(),
        initial_slots,
        capabilities: ClientCapabilities::default(),
        client: None,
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

    let make_mcp = |req_id: &str, server: &str| PermissionPrompt {
        permission_request_id: req_id.to_string(),
        tool_call_id: ToolCallId::from(format!("tc-{req_id}")),
        title: format!("MCP Tool {server}"),
        tool_type: ToolCallType::Execute,
        is_question: false,
        raw_input_preview: None,
        options: vec![
            PermissionOption {
                option_id: "allow".to_string(),
                name: "Allow".to_string(),
                option_type: PermissionOptionType::AllowOnce,
                warning: None,
            },
            PermissionOption {
                option_id: "deny".to_string(),
                name: "Deny".to_string(),
                option_type: PermissionOptionType::RejectOnce,
                warning: None,
            },
        ],
        subagent_id: None,
        subagent_label: None,
        mcp_target: McpPermissionTarget::new(server, Some("run".to_string())),
    };

    let make_shell = |req_id: &str| PermissionPrompt {
        permission_request_id: req_id.to_string(),
        tool_call_id: ToolCallId::from(format!("tc-{req_id}")),
        title: "Run cargo test".to_string(),
        tool_type: ToolCallType::Execute,
        is_question: false,
        raw_input_preview: None,
        options: vec![
            PermissionOption {
                option_id: "allow".to_string(),
                name: "Allow".to_string(),
                option_type: PermissionOptionType::AllowOnce,
                warning: None,
            },
            PermissionOption {
                option_id: "deny".to_string(),
                name: "Deny".to_string(),
                option_type: PermissionOptionType::RejectOnce,
                warning: None,
            },
        ],
        subagent_id: None,
        subagent_label: None,
        mcp_target: None,
    };

    // 1. Default OFF: MCP + shell both prompt in Auto mode.
    let (tx_mcp1, rx_mcp1) = oneshot::channel();
    let (tx_shell1, rx_shell1) = oneshot::channel();

    events_tx
        .send(ClientEvent::PermissionRequested {
            prompt: make_mcp("mcp-1", "fastsh"),
            responder: tx_mcp1,
        })
        .unwrap();

    events_tx
        .send(ClientEvent::PermissionRequested {
            prompt: make_shell("shell-1"),
            responder: tx_shell1,
        })
        .unwrap();

    active.drain_pending_events().await;
    assert_eq!(active.attach(None).0.slots.pending_permissions.len(), 2);

    // 2. Toggle ON live: queued MCP prompt is auto-approved immediately, shell stays pending.
    active.set_auto_allow_mcp_in_auto_mode(true);

    assert_eq!(
        rx_mcp1.await.unwrap(),
        PermissionDecision::Selected {
            option_id: "allow".to_string()
        }
    );

    let pending = active.attach(None).0.slots.pending_permissions;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].permission_request_id, "shell-1");

    active
        .respond_permission(
            "shell-1",
            PermissionDecision::Selected {
                option_id: "allow".to_string(),
            },
        )
        .unwrap();

    assert_eq!(
        rx_shell1.await.unwrap(),
        PermissionDecision::Selected {
            option_id: "allow".to_string()
        }
    );

    // 3. Any other MCP server auto-approves in Auto mode, while non-MCP shell still prompts.
    let (tx_mcp2, rx_mcp2) = oneshot::channel();
    let (tx_shell2, _rx_shell2) = oneshot::channel();

    events_tx
        .send(ClientEvent::PermissionRequested {
            prompt: make_mcp("mcp-2", "renderdoc"),
            responder: tx_mcp2,
        })
        .unwrap();

    events_tx
        .send(ClientEvent::PermissionRequested {
            prompt: make_shell("shell-2"),
            responder: tx_shell2,
        })
        .unwrap();

    active.drain_pending_events().await;

    assert_eq!(
        rx_mcp2.await.unwrap(),
        PermissionDecision::Selected {
            option_id: "allow".to_string()
        }
    );

    let pending = active.attach(None).0.slots.pending_permissions;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].permission_request_id, "shell-2");

    // 4. Switch out of Auto mode (to "ask"): MCP prompts again even while toggle is ON.
    events_tx
        .send(ClientEvent::ModeChanged {
            mode_id: "ask".to_string(),
        })
        .unwrap();

    let (tx_mcp3, _rx_mcp3) = oneshot::channel();

    events_tx
        .send(ClientEvent::PermissionRequested {
            prompt: make_mcp("mcp-3", "fastsh"),
            responder: tx_mcp3,
        })
        .unwrap();

    active.drain_pending_events().await;
    let pending = active.attach(None).0.slots.pending_permissions;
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
    let (tx_mcp4, _rx_mcp4) = oneshot::channel();

    events_tx
        .send(ClientEvent::PermissionRequested {
            prompt: make_mcp("mcp-4", "fastsh"),
            responder: tx_mcp4,
        })
        .unwrap();

    active.drain_pending_events().await;

    assert!(
        active
            .attach(None)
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
    let dir = TempDir::new().expect("temp dir");
    let db = Database::open_in_memory().expect("db");
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
    let chat_id = ChatId::from("chat-compacted");

    let record = ChatRecord {
        chat_id: chat_id.clone(),
        workspace_id: WorkspaceId::from("ws-cmp"),
        provider_id: None,
        provider_type: ProviderType::Claude,
        external_chat_id: ExternalChatId::from("ext-cmp"),
        cwd: dir.path().to_string_lossy().to_string(),
        title: "Compacted test".to_string(),
        custom_title: None,
        lifecycle: ChatLifecycle::Open,
        hibernated: false,
        pinned: false,
        chat_type: ChatType::Main,
        parent_chat_id: None,
        forked_from_turn: None,
        forked_from_item_id: None,
        tab_order: 0,
        last_mode_id: None,
        last_model_id: None,
        last_thought_level: None,
        pending_handoff_text: None,
        usage: None,
        plan: Vec::new(),
        backend_meta: ChatBackendMeta::default(),
        created_at_ms: 1,
        updated_at_ms: 1,
        last_activity_at_ms: None,
        archived_at_ms: None,
    };

    let ws_seed = WorkspaceConfig {
        id: WorkspaceId::from("ws-cmp"),
        name: "WS".to_string(),
        root_path: dir.path().to_string_lossy().to_string(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1,
        updated_at_ms: 1,
    };

    let rec_seed = record.clone();

    db.write(move |db| {
        db.upsert_workspace(&ws_seed, None)?;
        db.upsert_chat(&rec_seed)
    })
    .await
    .expect("seed");

    let (events_tx, events_rx) = mpsc::unbounded_channel();

    let active = ActiveChat::open(ActiveChatInit {
        record,
        initial_items: Vec::new(),
        initial_slots: ViewSlots {
            phase: ChatPhase::Ready,
            ..ViewSlots::default()
        },
        capabilities: ClientCapabilities::default(),
        client: None,
        events_rx: Some(events_rx),
        publisher_config: ViewPublisherConfig::default(),
        db: db.clone(),
        blobs,
        thought_level_memory: None,
        mcp_approvals: None,
        auto_allow_mcp_in_auto_mode: false,
        prompt_injector: None,
    })
    .await;

    let _ = events_tx.send(ClientEvent::AssistantTextDelta {
        delta: "Before compaction".to_string(),
    });
    let _ = events_tx.send(ClientEvent::ContextCompacted { message: None });
    let _ = events_tx.send(ClientEvent::ContextCompacted {
        message: Some("Duplicate".to_string()),
    });
    let _ = events_tx.send(ClientEvent::AssistantTextDelta {
        delta: "After compaction".to_string(),
    });
    let _ = events_tx.send(ClientEvent::ContextCompacted { message: None });

    active.drain_pending_events().await;
    let (snapshot, _) = active.attach(None);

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
    let dir = TempDir::new().expect("temp dir");
    let db = Database::open_in_memory().expect("db");
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));

    let record = ChatRecord {
        chat_id: ChatId::from("chat-art-review"),
        workspace_id: WorkspaceId::from("ws-art"),
        provider_id: None,
        provider_type: ProviderType::Antigravity,
        external_chat_id: ExternalChatId::from("ext-art"),
        cwd: dir.path().to_string_lossy().to_string(),
        title: "Plan review test".to_string(),
        custom_title: None,
        lifecycle: ChatLifecycle::Open,
        hibernated: false,
        pinned: false,
        chat_type: ChatType::Main,
        parent_chat_id: None,
        forked_from_turn: None,
        forked_from_item_id: None,
        tab_order: 0,
        last_mode_id: None,
        last_model_id: None,
        last_thought_level: None,
        pending_handoff_text: None,
        usage: None,
        plan: Vec::new(),
        backend_meta: ChatBackendMeta::default(),
        created_at_ms: 1,
        updated_at_ms: 1,
        last_activity_at_ms: None,
        archived_at_ms: None,
    };

    let ws_seed = WorkspaceConfig {
        id: WorkspaceId::from("ws-art"),
        name: "WS".to_string(),
        root_path: dir.path().to_string_lossy().to_string(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1,
        updated_at_ms: 1,
    };

    let rec_seed = record.clone();

    db.write(move |db| {
        db.upsert_workspace(&ws_seed, None)?;
        db.upsert_chat(&rec_seed)
    })
    .await
    .expect("seed");

    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let client: SharedAgentClient = Arc::new(ImmediateReplyClient {
        events_tx: events_tx.clone(),
    });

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
        blobs,
        thought_level_memory: None,
        mcp_approvals: None,
        auto_allow_mcp_in_auto_mode: false,
        prompt_injector: None,
    })
    .await;

    let _ = events_tx.send(ClientEvent::ArtifactUpserted(ArtifactUpsertData {
        artifact_id: "plan-1".to_string(),
        artifact_type: ArtifactType::Plan,
        title: "implementation_plan.md".to_string(),
        summary: Some("Initial plan".to_string()),
        path: Some("implementation_plan.md".to_string()),
        request_feedback: true,
        status: ArtifactStatus::AwaitingReview,
    }));

    active.drain_pending_events().await;
    let (snap_before, _) = active.attach(None);

    assert_eq!(
        snap_before
            .slots
            .latest_plan_artifact
            .as_ref()
            .map(|art| art.status),
        Some(ArtifactStatus::AwaitingReview)
    );

    active
        .submit_prompt("Change step 2 instead".to_string(), Vec::new(), Vec::new())
        .expect("submit follow-up");

    for _ in 0..50 {
        if active.phase() == ChatPhase::Ready {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }

    let (snap_after_continue, _) = active.attach(None);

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

    let _ = events_tx.send(ClientEvent::ArtifactUpserted(ArtifactUpsertData {
        artifact_id: "plan-2".to_string(),
        artifact_type: ArtifactType::Plan,
        title: "implementation_plan.md".to_string(),
        summary: Some("Revised plan".to_string()),
        path: Some("implementation_plan.md".to_string()),
        request_feedback: true,
        status: ArtifactStatus::AwaitingReview,
    }));

    active.drain_pending_events().await;
    assert!(active.set_artifact_status("plan-2", ArtifactStatus::Approved));

    active
        .submit_prompt(
            "Proceed with implementation_plan.md".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit proceed");

    for _ in 0..50 {
        if active.phase() == ChatPhase::Ready {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }

    let (snap_after_approve, _) = active.attach(None);

    assert_eq!(
        snap_after_approve
            .slots
            .latest_plan_artifact
            .as_ref()
            .map(|art| (art.artifact_id.as_str(), art.status)),
        Some(("plan-2", ArtifactStatus::Approved))
    );
}

#[test]
fn dismiss_superseded_artifact_reviews_uses_turn_order() {
    let mut items = vec![
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u1"),
            turn: 1,
            text: "Draft a plan".to_string(),
            attachments: Vec::new(),
            references: None,
            created_at_ms: 1,
        })),
        TranscriptItem::Artifact(Box::new(ArtifactItem {
            id: TranscriptItemId::from("artifact-old"),
            turn: 1,
            artifact_id: "old-plan".to_string(),
            artifact_type: ArtifactType::Plan,
            title: "old.md".to_string(),
            summary: None,
            path: Some("old.md".to_string()),
            request_feedback: true,
            status: ArtifactStatus::AwaitingReview,
            created_at_ms: 2,
        })),
        TranscriptItem::Artifact(Box::new(ArtifactItem {
            id: TranscriptItemId::from("artifact-updated-in-place"),
            turn: 2,
            artifact_id: "latest-plan".to_string(),
            artifact_type: ArtifactType::Plan,
            title: "latest.md".to_string(),
            summary: None,
            path: Some("latest.md".to_string()),
            request_feedback: true,
            status: ArtifactStatus::AwaitingReview,
            created_at_ms: 4,
        })),
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u2"),
            turn: 2,
            text: "Revise it".to_string(),
            attachments: Vec::new(),
            references: None,
            created_at_ms: 3,
        })),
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
    struct PlanOnFirstTurnClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        prompts: Mutex<usize>,
    }

    impl TestAgentClient for PlanOnFirstTurnClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let tx = self.events_tx.clone();

            let turn_num = {
                let mut count = self.prompts.lock();
                *count += 1;
                *count
            };

            Box::pin(async move {
                if turn_num == 1 {
                    let _ = tx.send(ClientEvent::PlanUpdated(vec![
                        PlanStep {
                            content: "Inspect layout".to_string(),
                            status: PlanStepStatus::Completed,
                            priority: None,
                        },
                        PlanStep {
                            content: "Render chip".to_string(),
                            status: PlanStepStatus::Completed,
                            priority: None,
                        },
                    ]));
                }

                let _ = tx.send(ClientEvent::AssistantTextDelta {
                    delta: format!("Reply {turn_num}"),
                });

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }
    }

    let dir = TempDir::new().expect("temp dir");
    let db = Database::open_in_memory().expect("db");
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));

    let record = ChatRecord {
        chat_id: ChatId::from("chat-plan-turn"),
        workspace_id: WorkspaceId::from("ws-plan"),
        provider_id: None,
        provider_type: ProviderType::Antigravity,
        external_chat_id: ExternalChatId::from("ext-plan-turn"),
        cwd: dir.path().to_string_lossy().to_string(),
        title: "Plan persistence test".to_string(),
        custom_title: None,
        lifecycle: ChatLifecycle::Open,
        hibernated: false,
        pinned: false,
        chat_type: ChatType::Main,
        parent_chat_id: None,
        forked_from_turn: None,
        forked_from_item_id: None,
        tab_order: 0,
        last_mode_id: None,
        last_model_id: None,
        last_thought_level: None,
        pending_handoff_text: None,
        usage: None,
        plan: Vec::new(),
        backend_meta: ChatBackendMeta::default(),
        created_at_ms: 1,
        updated_at_ms: 1,
        last_activity_at_ms: None,
        archived_at_ms: None,
    };

    let ws_seed = WorkspaceConfig {
        id: WorkspaceId::from("ws-plan"),
        name: "WS".to_string(),
        root_path: dir.path().to_string_lossy().to_string(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1,
        updated_at_ms: 1,
    };

    let rec_seed = record.clone();

    db.write(move |db| {
        db.upsert_workspace(&ws_seed, None)?;
        db.upsert_chat(&rec_seed)
    })
    .await
    .expect("seed");

    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let client: SharedAgentClient = Arc::new(PlanOnFirstTurnClient {
        events_tx,
        prompts: Mutex::new(0),
    });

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
        blobs,
        thought_level_memory: None,
        mcp_approvals: None,
        auto_allow_mcp_in_auto_mode: false,
        prompt_injector: None,
    })
    .await;

    active
        .submit_prompt("Turn 1".to_string(), Vec::new(), Vec::new())
        .expect("submit turn 1");

    for _ in 0..50 {
        if active.phase() == ChatPhase::Ready {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }

    let (snap1, _) = active.attach(None);
    assert_eq!(snap1.slots.plan.len(), 2);

    let turn1_status = snap1
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::TurnStatus(status) if status.turn == 1 => Some(status),
            _ => None,
        })
        .expect("turn 1 status");

    assert_eq!(
        turn1_status.plan.as_ref().map(Vec::len),
        Some(2),
        "Turn 1 TurnStatusItem must snapshot completed plan steps"
    );

    active
        .submit_prompt("Turn 2".to_string(), Vec::new(), Vec::new())
        .expect("submit turn 2");

    for _ in 0..50 {
        if active.phase() == ChatPhase::Ready {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }

    let (snap2, _) = active.attach(None);
    assert!(
        snap2.slots.plan.is_empty(),
        "starting Turn 2 without a new plan must clear slots.plan"
    );

    let turn1_after = snap2
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::TurnStatus(status) if status.turn == 1 => Some(status),
            _ => None,
        })
        .expect("turn 1 status after turn 2");

    let turn2_after = snap2
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::TurnStatus(status) if status.turn == 2 => Some(status),
            _ => None,
        })
        .expect("turn 2 status");

    assert_eq!(turn1_after.plan.as_ref().map(Vec::len), Some(2));
    assert!(turn2_after.plan.is_none());
}

#[tokio::test]
async fn completed_turn_promotes_trailing_in_progress_plan_step_in_slot_and_snapshot() {
    struct TrailingInProgressPlanClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        prompts: Mutex<u32>,
    }

    impl TestAgentClient for TrailingInProgressPlanClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let tx = self.events_tx.clone();

            let turn_num = {
                let mut count = self.prompts.lock();
                *count += 1;
                *count
            };

            Box::pin(async move {
                match turn_num {
                    1 => {
                        let _ = tx.send(ClientEvent::PlanUpdated(vec![
                            PlanStep {
                                content: "Rename worker".to_string(),
                                status: PlanStepStatus::Completed,
                                priority: None,
                            },
                            PlanStep {
                                content: "Fix CI token permissions".to_string(),
                                status: PlanStepStatus::InProgress,
                                priority: None,
                            },
                        ]));

                        let _ = tx.send(ClientEvent::AssistantTextDelta {
                            delta: "All done.".to_string(),
                        });

                        Ok(PromptOutcome {
                            stop_reason: PromptStopReason::EndTurn,
                            usage: None,
                        })
                    }
                    2 => {
                        let _ = tx.send(ClientEvent::PlanUpdated(vec![
                            PlanStep {
                                content: "Step 1".to_string(),
                                status: PlanStepStatus::Completed,
                                priority: None,
                            },
                            PlanStep {
                                content: "Step 2".to_string(),
                                status: PlanStepStatus::InProgress,
                                priority: None,
                            },
                            PlanStep {
                                content: "Step 3".to_string(),
                                status: PlanStepStatus::Pending,
                                priority: None,
                            },
                        ]));

                        let _ = tx.send(ClientEvent::AssistantTextDelta {
                            delta: "Need confirmation before step 3.".to_string(),
                        });

                        Ok(PromptOutcome {
                            stop_reason: PromptStopReason::EndTurn,
                            usage: None,
                        })
                    }
                    _ => {
                        let _ = tx.send(ClientEvent::PlanUpdated(vec![
                            PlanStep {
                                content: "Step A".to_string(),
                                status: PlanStepStatus::Completed,
                                priority: None,
                            },
                            PlanStep {
                                content: "Step B".to_string(),
                                status: PlanStepStatus::InProgress,
                                priority: None,
                            },
                        ]));

                        Ok(PromptOutcome {
                            stop_reason: PromptStopReason::Cancelled,
                            usage: None,
                        })
                    }
                }
            })
        }
    }

    let dir = TempDir::new().expect("temp dir");

    let db = Database::open_in_memory().expect("open db");

    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
    let chat_id = ChatId::from("chat-plan-trailing-settle");

    let record = ChatRecord {
        chat_id: chat_id.clone(),
        workspace_id: WorkspaceId::from("ws-plan-trailing"),
        provider_id: None,
        provider_type: ProviderType::Antigravity,
        external_chat_id: ExternalChatId::from("ext-plan-trailing"),
        cwd: dir.path().to_string_lossy().to_string(),
        title: "Trailing Plan".to_string(),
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
        usage: None,
        plan: Vec::new(),
        backend_meta: ChatBackendMeta::default(),
        created_at_ms: 1,
        updated_at_ms: 1,
        last_activity_at_ms: None,
        archived_at_ms: None,
    };

    let ws_seed = WorkspaceConfig {
        id: WorkspaceId::from("ws-plan-trailing"),
        name: "WS".to_string(),
        root_path: dir.path().to_string_lossy().to_string(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1,
        updated_at_ms: 1,
    };

    let rec_seed = record.clone();

    db.write(move |db| {
        db.upsert_workspace(&ws_seed, None)?;
        db.upsert_chat(&rec_seed)
    })
    .await
    .expect("seed");

    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let client: SharedAgentClient = Arc::new(TrailingInProgressPlanClient {
        events_tx,
        prompts: Mutex::new(0),
    });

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
        blobs,
        thought_level_memory: None,
        mcp_approvals: None,
        auto_allow_mcp_in_auto_mode: false,
        prompt_injector: None,
    })
    .await;

    // Turn 1: completed with trailing InProgress and no Pending -> promoted to Completed.
    active
        .submit_prompt("Turn 1".to_string(), Vec::new(), Vec::new())
        .expect("submit turn 1");

    for _ in 0..50 {
        if active.phase() == ChatPhase::Ready {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }

    let (snap1, _) = active.attach(None);

    assert!(
        snap1
            .slots
            .plan
            .iter()
            .all(|step| step.status == PlanStepStatus::Completed),
        "slots.plan must promote trailing InProgress steps on normal completion"
    );

    let turn1_status = snap1
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::TurnStatus(status) if status.turn == 1 => Some(status),
            _ => None,
        })
        .expect("turn 1 status");

    assert!(
        turn1_status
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
        .expect("submit turn 2");

    for _ in 0..50 {
        if active.phase() == ChatPhase::Ready {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }

    let (snap2, _) = active.attach(None);

    let turn2_status = snap2
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::TurnStatus(status) if status.turn == 2 => Some(status),
            _ => None,
        })
        .expect("turn 2 status");
    let turn2_plan = turn2_status.plan.as_ref().expect("turn 2 plan");
    assert_eq!(turn2_plan[1].status, PlanStepStatus::InProgress);
    assert_eq!(turn2_plan[2].status, PlanStepStatus::Pending);

    // Turn 3: cancelled with trailing InProgress -> InProgress stays untouched.
    active
        .submit_prompt("Turn 3".to_string(), Vec::new(), Vec::new())
        .expect("submit turn 3");

    for _ in 0..50 {
        if active.phase() == ChatPhase::Ready {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }

    let (snap3, _) = active.attach(None);

    let turn3_status = snap3
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::TurnStatus(status) if status.turn == 3 => Some(status),
            _ => None,
        })
        .expect("turn 3 status");
    let turn3_plan = turn3_status.plan.as_ref().expect("turn 3 plan");
    assert_eq!(turn3_status.status, TurnOutcome::Cancelled);
    assert_eq!(turn3_plan[1].status, PlanStepStatus::InProgress);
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
                    *active_model.lock() = value.clone();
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

    let dir = tempfile::tempdir().expect("temp dir");
    let db = Database::open_in_memory().expect("db");
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
    let memory = Arc::new(Mutex::new(ModelThoughtLevelMemory::new()));

    let ws_id = WorkspaceId::from("ws-sync-test");
    let chat_id = ChatId::from("chat-sync-test");

    let record = ChatRecord {
        chat_id: chat_id.clone(),
        workspace_id: ws_id.clone(),
        external_chat_id: ExternalChatId::from("local-1"),
        provider_id: None,
        provider_type: ProviderType::Antigravity,
        title: String::new(),
        custom_title: None,
        cwd: dir.path().to_string_lossy().to_string(),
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
        usage: None,
        plan: Vec::new(),
        backend_meta: ChatBackendMeta::default(),
        created_at_ms: 1,
        updated_at_ms: 1,
        last_activity_at_ms: None,
        archived_at_ms: None,
    };

    let ws_seed = WorkspaceConfig {
        id: ws_id.clone(),
        name: "Test".to_string(),
        root_path: dir.path().to_string_lossy().to_string(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1,
        updated_at_ms: 1,
    };

    let rec_seed = record.clone();

    db.write(move |db| {
        db.upsert_workspace(&ws_seed, None)?;
        db.upsert_chat(&rec_seed)
    })
    .await
    .expect("seed");

    // Open dormant ActiveChat initially associated with antigravity.
    let active = ActiveChat::open(ActiveChatInit {
        record,
        initial_items: Vec::new(),
        initial_slots: ViewSlots::default(),
        capabilities: ClientCapabilities::default(),
        client: None,
        events_rx: None,
        publisher_config: ViewPublisherConfig::default(),
        db: db.clone(),
        blobs,
        thought_level_memory: Some(Arc::clone(&memory)),
        mcp_approvals: None,
        auto_allow_mcp_in_auto_mode: false,
        prompt_injector: None,
    })
    .await;

    // Switch provider on dormant chat before attaching Codex client.
    active.sync_provider(
        ProviderId::from("codex-custom"),
        ProviderType::Codex,
        Some(Arc::clone(&memory)),
    );

    assert_eq!(active.core.lock().provider_id.as_str(), "codex-custom");
    assert_eq!(active.core.lock().provider_kind, ProviderType::Codex);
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

    active.attach_client(
        ExternalChatId::from("ext-sync"),
        ClientCapabilities::default(),
        client,
        events_rx,
    );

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
        .expect("submit prompt");

    // Let the turn task reach the config_mutation_lock barrier, then release the switch.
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
