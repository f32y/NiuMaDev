use std::collections::BTreeMap;
use std::path::PathBuf;

use nmd_base::id::{BackgroundTaskId, BlobId, McpServerId, ProviderId, SubagentId, WorkspaceId};
use nmd_protocol::chat::{
    BackgroundTask, BackgroundTaskStatus, BackgroundTaskType, BlobRef, ContextUsage, PlanStep,
    PlanStepPriority, PlanStepStatus, SubagentStatus, SubagentSummary, TranscriptItem,
};
use nmd_protocol::fixtures::{
    assistant_msg_with_images, set_item_timestamp, user_msg_with_attachments,
};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::trust::WorkspaceTrustPolicy;
use nmd_storage::mcp::{McpServerConfig, McpServerScope, McpTransportConfig};
use nmd_storage::provider::{
    ClaudeProviderOptions, ModelThoughtLevelSpec, ModelThoughtLevelsPolicy, PromptCacheTtl,
    ProviderConfig, ProviderEnvVar, ProviderModelSettings, ProviderOptions, ThoughtLevelOption,
};
use nmd_storage::records::{ChatRecord, WorkspaceConfig};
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
        accent_color: Some("#d97757".to_string()),
        is_builtin: false,
        options: ProviderOptions::Claude(ClaudeProviderOptions {
            allow_bypass_permissions: true,
            ..ClaudeProviderOptions::default()
        }),
        models: Some(ProviderModelSettings {
            default_model: Some("claude-opus-4-6".to_string()),
            default_thought_level: Some("high".to_string()),
            model_thought_specs,
            ..ProviderModelSettings::default()
        }),
        prompt_cache_ttl: Some(PromptCacheTtl::FiveMinutes),
        sort_order: 1,
        ..ProviderConfig::test(id, "Claude Custom", ProviderType::Claude)
    }
}

pub(super) fn make_secret_env(id: &str, name: &str, value: &str) -> ProviderEnvVar {
    ProviderEnvVar {
        id: id.to_string(),
        name: name.to_string(),
        value: value.to_string(),
        enabled: true,
        sensitive: true,
        unset: None,
        redacted: None,
    }
}

pub(super) fn make_workspace(
    id: &str,
    path: &str,
    default_provider: Option<&str>,
) -> WorkspaceConfig {
    WorkspaceConfig {
        additional_dirs: vec!["/extra/dir".to_string()],
        trust_policy: Some(WorkspaceTrustPolicy::PreTrust),
        default_provider_id: default_provider.map(ProviderId::from),
        updated_at_ms: 200,
        ..WorkspaceConfig::test(id, "Repo", path)
    }
}

pub(super) fn make_chat(id: &str, ws_id: &str, provider_id: Option<&str>) -> ChatRecord {
    ChatRecord {
        last_model_id: Some("claude-opus-4-6".to_string()),
        last_thought_level: Some("xhigh".to_string()),
        usage: Some(ContextUsage::new(1500, 200_000)),
        plan: vec![PlanStep {
            content: "Audit schema".to_string(),
            status: PlanStepStatus::Completed,
            priority: Some(PlanStepPriority::High),
        }],
        ..ChatRecord::test(id, ws_id, provider_id, "/repo")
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
    let mut item = user_msg_with_attachments(id, turn, text, attachments);
    set_item_timestamp(&mut item, ts);
    item
}

pub(super) fn make_assistant_item(
    id: &str,
    turn: u32,
    text: &str,
    images: Option<Vec<BlobRef>>,
    streaming: bool,
    ts: u64,
) -> TranscriptItem {
    let mut item = assistant_msg_with_images(id, turn, text, images, streaming);
    set_item_timestamp(&mut item, ts);
    item
}

pub(super) fn make_subagent_summary(id: &str, parent: Option<&str>) -> SubagentSummary {
    SubagentSummary {
        subagent_id: SubagentId::from(id),
        parent_subagent_id: parent.map(SubagentId::from),
        turn: 1,
        label: format!("Agent {id}"),
        agent_type: Some("research".to_string()),
        model: None,
        effort: None,
        status: SubagentStatus::Running,
        started_at_ms: 100,
        settled_at_ms: None,
        tokens: None,
        tool_count: None,
        current_operation: None,
        last_message: None,
        error: None,
        is_background: false,
        can_stop: true,
        has_transcript: true,
    }
}

pub(super) fn make_background_task(
    id: &str,
    group_id: &str,
    turn: u32,
    label: &str,
    status: BackgroundTaskStatus,
    started_at_ms: u64,
) -> BackgroundTask {
    BackgroundTask {
        task_id: BackgroundTaskId::from(id),
        group_id: group_id.to_string(),
        turn,
        task_type: BackgroundTaskType::Command,
        label: label.to_string(),
        command: None,
        cwd: None,
        status,
        started_at_ms,
        settled_at_ms: None,
        duration_ms: None,
        exit_code: None,
        progress: None,
        summary: None,
        error: None,
        output_preview: None,
        output_file: None,
        resource_links: None,
        parent_tool_call_id: None,
        parent_subagent_id: None,
        can_stop: Some(false),
        has_output: Some(false),
        is_daemon: None,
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
