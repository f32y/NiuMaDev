use std::collections::BTreeMap;
use std::path::PathBuf;

use nmd_base::id::{
    BlobId, ChatId, DeviceId, ExternalChatId, McpServerId, ProviderId, TerminalId,
    TranscriptItemId, WorkspaceId,
};
use nmd_protocol::chat::{
    AssistantMessageItem, BlobRef, ChatBackendMeta, ContextUsage, PlanStep, PlanStepPriority,
    PlanStepStatus, TranscriptItem, UserMessageItem,
};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::remote::RemoteDevicePlatform;
use nmd_protocol::trust::WorkspaceTrustPolicy;
use nmd_protocol::workspace::{ChatLifecycle, ChatType, WorkspaceType};
use nmd_storage::mcp::{McpServerConfig, McpServerScope, McpTransportConfig};
use nmd_storage::provider::{
    ClaudeProviderOptions, ModelThoughtLevelSpec, ModelThoughtLevelsPolicy, PromptCacheTtl,
    ProviderConfig, ProviderModelSettings, ProviderOptions, ThoughtLevelOption,
};
use nmd_storage::records::{
    ChatRecord, StoredRemotePairedDevice, TerminalPlacement, TerminalRecord, WorkspaceConfig,
};
use nmd_storage::{CURRENT_SCHEMA_VERSION, Database, DbWrite, StorageError};
use rusqlite::Connection;
use tempfile::{TempDir, tempdir};

pub(super) fn make_claude_provider(id: &str) -> ProviderConfig {
    let mut model_thought_specs = BTreeMap::new();

    model_thought_specs.insert(
        "claude-opus-4-6".to_string(),
        ModelThoughtLevelSpec {
            supported: ModelThoughtLevelsPolicy::Custom {
                levels: vec![
                    ThoughtLevelOption {
                        value: "low".to_string(),
                        label: None,
                        description: None,
                    },
                    ThoughtLevelOption {
                        value: "xhigh".to_string(),
                        label: Some("Extra High".to_string()),
                        description: None,
                    },
                ],
            },
            default_level: Some("xhigh".to_string()),
        },
    );

    ProviderConfig {
        id: ProviderId::from(id),
        name: "Claude Custom".to_string(),
        icon: "claude".to_string(),
        accent_color: Some("#d97757".to_string()),
        enabled: true,
        is_builtin: false,
        options: ProviderOptions::Claude(ClaudeProviderOptions {
            binary_path: String::new(),
            config_dir: String::new(),
            allow_bypass_permissions: true,
            extra_args: vec![],
            debug_log: false,
            custom_api: None,
        }),
        env: vec![],
        models: Some(ProviderModelSettings {
            default_model: Some("claude-opus-4-6".to_string()),
            default_thought_level: Some("high".to_string()),
            model_thought_specs,
            ..ProviderModelSettings::default()
        }),
        prompt_cache_ttl: Some(PromptCacheTtl::FiveMinutes),
        sort_order: 1,
    }
}

pub(super) fn make_workspace(
    id: &str,
    path: &str,
    default_provider: Option<&str>,
) -> WorkspaceConfig {
    WorkspaceConfig {
        id: WorkspaceId::from(id),
        name: "Repo".to_string(),
        root_path: path.to_string(),
        additional_dirs: vec!["/extra/dir".to_string()],
        trust_policy: Some(WorkspaceTrustPolicy::PreTrust),
        default_provider_id: default_provider.map(ProviderId::from),
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 100,
        updated_at_ms: 200,
    }
}

pub(super) fn make_chat(id: &str, ws_id: &str, provider_id: Option<&str>) -> ChatRecord {
    ChatRecord {
        chat_id: ChatId::from(id),
        workspace_id: WorkspaceId::from(ws_id),
        provider_id: provider_id.map(ProviderId::from),
        provider_type: ProviderType::Claude,
        external_chat_id: ExternalChatId::from(format!("ext-{id}")),
        cwd: "/repo".to_string(),
        title: "Test chat".to_string(),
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
        last_model_id: Some("claude-opus-4-6".to_string()),
        last_thought_level: Some("xhigh".to_string()),
        usage: Some(ContextUsage::new(1500, 200_000)),
        plan: vec![PlanStep {
            content: "Audit schema".to_string(),
            status: PlanStepStatus::Completed,
            priority: Some(PlanStepPriority::High),
        }],
        backend_meta: ChatBackendMeta::default(),
        created_at_ms: 100,
        updated_at_ms: 200,
        last_activity_at_ms: Some(200),
        archived_at_ms: None,
    }
}

pub(super) fn make_blob_ref(blob_id: &BlobId, media_type: &str, byte_length: u64) -> BlobRef {
    BlobRef {
        blob_id: blob_id.clone(),
        media_type: media_type.to_string(),
        byte_length,
    }
}

pub(super) fn make_user_item(
    id: &str,
    turn: u32,
    text: &str,
    attachments: Vec<BlobRef>,
    ts: u64,
) -> TranscriptItem {
    TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: TranscriptItemId::from(id),
        turn,
        text: text.to_string(),
        attachments,
        references: None,
        created_at_ms: ts,
    }))
}

pub(super) fn make_assistant_item(
    id: &str,
    turn: u32,
    text: &str,
    images: Option<Vec<BlobRef>>,
    streaming: bool,
    ts: u64,
) -> TranscriptItem {
    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
        id: TranscriptItemId::from(id),
        turn,
        text: text.to_string(),
        images,
        async_questions: None,
        streaming,
        created_at_ms: ts,
    }))
}

pub(super) fn make_terminal(
    id: &str,
    ws_id: &str,
    placement: TerminalPlacement,
    cwd: &str,
    shell: &str,
    title: &str,
) -> TerminalRecord {
    TerminalRecord {
        id: TerminalId::from(id),
        workspace_id: WorkspaceId::from(ws_id),
        placement,
        profile_id: None,
        cwd: cwd.to_string(),
        shell: shell.to_string(),
        title: title.to_string(),
        custom_title: None,
        hibernated: false,
        created_at_ms: 100,
        updated_at_ms: 100,
    }
}

pub(super) fn make_paired_device(
    id: &str,
    public_key: &str,
    name: &str,
    platform: RemoteDevicePlatform,
    app_version: &str,
    ts: u64,
) -> StoredRemotePairedDevice {
    StoredRemotePairedDevice {
        device_id: DeviceId::from(id),
        public_key_b64: public_key.to_string(),
        name: name.to_string(),
        platform,
        app_version: app_version.to_string(),
        paired_at_ms: ts,
        last_seen_at_ms: ts,
        last_hello_ms: ts,
        push_endpoint: None,
        push_token: None,
        push_environment: None,
        push_key_enc: None,
        push_types: Vec::new(),
    }
}

pub(super) fn make_stdio_mcp(
    id: &str,
    name: &str,
    scope: McpServerScope,
    workspace_id: Option<WorkspaceId>,
    command: &str,
) -> McpServerConfig {
    McpServerConfig {
        id: McpServerId::from(id),
        name: name.to_string(),
        scope,
        workspace_id,
        enabled: true,
        updated_at_ms: 1_000,
        transport: McpTransportConfig::Stdio {
            command: command.to_string(),
            args: vec![],
            env: vec![],
            share_via_http: false,
        },
    }
}

/// Seeds a file-backed database, applies `downgrade_sql` to simulate an older schema version,
/// re-opens it to run migrations up to [`CURRENT_SCHEMA_VERSION`], and runs `verify`.
/// Returns `(TempDir, PathBuf)` so callers can optionally inspect raw SQLite tables afterward.
pub(super) fn run_migration_roundtrip(
    db_name: &str,
    seed: impl FnOnce(&mut DbWrite<'_>) -> Result<(), StorageError>,
    downgrade_sql: &str,
    verify: impl FnOnce(&mut DbWrite<'_>) -> Result<(), StorageError>,
) -> (TempDir, PathBuf) {
    let dir = tempdir().expect("temp dir");
    let db_path = dir.path().join(db_name);

    {
        let (db, ()) = Database::open_and_hydrate(&db_path, seed).expect("seed db");
        drop(db);
        let raw = Connection::open(&db_path).expect("open raw sqlite for downgrade");
        raw.execute_batch(downgrade_sql)
            .expect("apply downgrade sql");
    }

    let (upgraded, ()) = Database::open_and_hydrate(&db_path, |db| {
        assert_eq!(db.read().schema_version()?, CURRENT_SCHEMA_VERSION);
        verify(db)
    })
    .expect("migrate and verify db");
    drop(upgraded);

    (dir, db_path)
}
