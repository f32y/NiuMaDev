use std::collections::BTreeMap;

use nmd_base::id::{ChatId, DeviceId, ProviderId, WorkspaceId};
use nmd_protocol::chat::{ChatPhase, RewindScope};
use nmd_protocol::workspace::{ChatLifecycle, ChatType};
use nmd_remote_core::protocol::{
    ArtifactReviewAction, PromptSubmitIntent, REMOTE_PAIRING_SCHEME, REMOTE_PROTOCOL_MAJOR,
    REMOTE_PUSH_PAYLOAD_VERSION, RemoteChatSummary, RemoteClientHello, RemoteCommand,
    RemoteControlMessage, RemoteDevicePlatform, RemoteError, RemoteErrorCode, RemoteEvent,
    RemoteHostHello, RemotePushPayload, RemotePushType, RemoteResponseResult, UrlElicitationAction,
    is_valid_remote_device_id,
};
use serde_json::{Value, json};

#[test]
fn v3_remote_device_id_validation_rejects_ambiguous_crockford_chars() {
    assert!(is_valid_remote_device_id("0123456789abcdef"));
    assert!(is_valid_remote_device_id("0123456789ghjkmz"));
    assert!(!is_valid_remote_device_id("0123456789abcdei"));
    assert!(!is_valid_remote_device_id("0123456789abcdel"));
    assert!(!is_valid_remote_device_id("0123456789abcdeo"));
    assert!(!is_valid_remote_device_id("0123456789abcdeu"));
    assert!(!is_valid_remote_device_id("short"));
    assert!(!is_valid_remote_device_id("0123456789ABCDEF"));
}

#[test]
fn v3_remote_hello_and_push_round_trip() {
    assert_eq!(REMOTE_PROTOCOL_MAJOR, 3);
    assert_eq!(REMOTE_PAIRING_SCHEME, "nmd");
    assert_eq!(REMOTE_PUSH_PAYLOAD_VERSION, 3);

    let hello = RemoteClientHello {
        device_name: "iPhone 17".to_string(),
        platform: RemoteDevicePlatform::Ios,
        app_version: "3.0.0".to_string(),
        protocol_version: REMOTE_PROTOCOL_MAJOR,
        hello_ms: 1_750_000_000_000,
    };
    let encoded = serde_json::to_value(&hello).unwrap();
    let decoded: RemoteClientHello = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, hello);

    let host_hello: RemoteHostHello = serde_json::from_value(json!({
        "hostId": "0123456789abcdef",
        "hostName": "Studio Mac",
        "platform": "macos",
        "appVersion": "3.0.0",
        "protocolVersion": 3,
        "lanAddresses": ["192.168.1.10:47470"]
    }))
    .unwrap();
    assert_eq!(host_hello.host_id, DeviceId::from("0123456789abcdef"));
    assert_eq!(host_hello.protocol_version, 3);

    let push = RemotePushPayload {
        v: REMOTE_PUSH_PAYLOAD_VERSION,
        host: DeviceId::from("0123456789abcdef"),
        chat_id: ChatId::from("chat-99"),
        push_type: RemotePushType::ArtifactReviewNeeded,
        title: "Plan ready".to_string(),
        body: "Review migration plan".to_string(),
        at: 1_750_000_001_000,
    };
    let push_json = serde_json::to_value(&push).unwrap();

    assert_eq!(push_json["v"], 3);
    assert_eq!(push_json["chatId"], "chat-99");
    assert_eq!(push_json["pushType"], "artifact_review_needed");

    let decoded_push: RemotePushPayload = serde_json::from_value(push_json).unwrap();
    assert_eq!(decoded_push, push);
}

#[test]
fn v3_remote_control_messages_round_trip() {
    let mut answers = BTreeMap::new();
    answers.insert("target".to_string(), Value::String("ios".to_string()));

    let commands = vec![
        RemoteCommand::HostInfo,
        RemoteCommand::PromptSubmit {
            chat_id: ChatId::from("c-1"),
            text: "ship it".to_string(),
            attachments: Vec::new(),
            references: Vec::new(),
            intent: PromptSubmitIntent::Steer,
        },
        RemoteCommand::PermissionRespond {
            chat_id: ChatId::from("c-1"),
            request_id: "perm-1".to_string(),
            option_id: None,
        },
        RemoteCommand::QuestionRespond {
            chat_id: ChatId::from("c-1"),
            request_id: "q-1".to_string(),
            answers: Some(answers),
        },
        RemoteCommand::UrlElicitationRespond {
            chat_id: ChatId::from("c-1"),
            request_id: "url-1".to_string(),
            action: UrlElicitationAction::Accept,
        },
        RemoteCommand::ArtifactReview {
            chat_id: ChatId::from("c-1"),
            artifact_id: "art-1".to_string(),
            action: ArtifactReviewAction::Approve,
        },
        RemoteCommand::ChatRewind {
            chat_id: ChatId::from("c-1"),
            target_turn: 2,
            scope: RewindScope::ConversationAndFiles,
        },
    ];

    for (index, command) in commands.into_iter().enumerate() {
        let message = RemoteControlMessage::Request {
            id: format!("req-{index}"),
            command: Box::new(command),
        };
        let raw = serde_json::to_string(&message).unwrap();
        let parsed: RemoteControlMessage = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed, message);
    }

    let err_response = RemoteControlMessage::Response {
        id: "req-err".to_string(),
        result: RemoteResponseResult::Err {
            error: RemoteError::new(RemoteErrorCode::AlreadyResolved, "handled on desktop"),
        },
    };
    let err_raw = serde_json::to_string(&err_response).unwrap();
    let err_parsed: RemoteControlMessage = serde_json::from_str(&err_raw).unwrap();
    assert_eq!(err_parsed, err_response);

    let summary = RemoteChatSummary {
        chat_id: ChatId::from("c-1"),
        workspace_id: WorkspaceId::from("w-1"),
        provider_id: ProviderId::from("p-1"),
        title: "Build iOS".to_string(),
        custom_title: None,
        lifecycle: ChatLifecycle::Open,
        chat_type: ChatType::Main,
        parent_chat_id: None,
        phase: ChatPhase::Prompting,
        is_hibernated: false,
        has_pending_permission: false,
        has_pending_question: false,
        has_pending_url_elicitation: false,
        has_artifact_review: false,
        has_unread: true,
        active_subagent_count: 1,
        active_bg_task_count: 0,
        latest_preview: Some("Working on remote_core".to_string()),
        plan_completed: 2,
        plan_total: 5,
        changed_files_count: 3,
        created_at_ms: 100,
        updated_at_ms: 200,
    };

    assert_eq!(summary.display_title(), "Build iOS");
    assert!(summary.is_working());
    assert!(!summary.needs_attention());

    let event = RemoteControlMessage::Event {
        event: Box::new(RemoteEvent::ChatSummaryChanged {
            summary: Box::new(summary),
        }),
    };
    let event_raw = serde_json::to_string(&event).unwrap();
    let event_parsed: RemoteControlMessage = serde_json::from_str(&event_raw).unwrap();
    assert_eq!(event_parsed, event);
}

#[test]
fn quota_remote_commands_and_events_round_trip() {
    use nmd_base::id::ProviderId;
    use nmd_protocol::provider::ProviderType;
    use nmd_protocol::quota::{
        ProviderQuotaSnapshot, ProviderQuotaSource, ProviderQuotaStatus, QuotaWindow,
        QuotaWindowType,
    };

    let cmds = [
        RemoteCommand::ProviderGetQuotas,
        RemoteCommand::ProviderRefreshQuota {
            provider_id: Some(ProviderId::from("claude-code")),
            force: true,
        },
        RemoteCommand::ProviderRefreshQuota {
            provider_id: None,
            force: false,
        },
    ];

    for cmd in cmds {
        let msg = RemoteControlMessage::Request {
            id: "q1".to_string(),
            command: Box::new(cmd),
        };
        let encoded = serde_json::to_string(&msg).unwrap();
        let decoded: RemoteControlMessage = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, msg);
    }

    let snap = ProviderQuotaSnapshot {
        provider_id: ProviderId::from("codex"),
        provider_type: ProviderType::Codex,
        status: ProviderQuotaStatus::Ok,
        source: Some(ProviderQuotaSource::Rpc),
        plan_type: Some("pro".to_string()),
        email: Some("dev@example.com".to_string()),
        windows: vec![QuotaWindow {
            id: "primary".to_string(),
            window_type: QuotaWindowType::Session,
            label: "Session".to_string(),
            label_i18n_key: None,
            group: None,
            group_description: None,
            used_percent: 33.5,
            resets_at_ms: Some(1_750_005_000_000),
            window_duration_mins: Some(300),
        }],
        extra_usage: None,
        checked_at_ms: 1_750_000_000_000,
        updated_at_ms: Some(1_750_000_000_000),
        unavailable_reason: None,
        error: None,
        retry_at_ms: None,
    };

    let event = RemoteControlMessage::Event {
        event: Box::new(RemoteEvent::ProviderQuotas { quotas: vec![snap] }),
    };
    let encoded = serde_json::to_string(&event).unwrap();
    let decoded: RemoteControlMessage = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, event);
}
