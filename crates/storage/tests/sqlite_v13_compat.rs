use std::collections::{BTreeMap, HashSet};
use std::slice;

use nmt_protocol::chat::{
    AssistantMessageItem, BackgroundTask, BackgroundTaskItem, BackgroundTaskKind,
    BackgroundTaskStatus, BlobRef, ContextUsage, HtmlRenderRef, PlanStep, PlanStepStatus,
    SubagentItem, SubagentStatus, SubagentSummary, ToolCallItem, ToolCallKind, ToolCallStatus,
    TranscriptItem, UserMessageItem,
};
use nmt_protocol::id::{
    BackgroundTaskId, BlobId, ChatId, DeviceId, ExternalChatId, HtmlRenderId, McpServerId,
    ProviderId, SubagentId, ThemeId, ToolCallId, TranscriptItemId, WorkspaceId,
};
use nmt_protocol::mcp::{McpKeyValueEntry, McpServerConfig, McpServerScope, McpTransportConfig};
use nmt_protocol::provider::{
    ClaudeProviderOptions, DiscoveredProviderModel, PromptCacheTtl, ProviderConfig, ProviderEnvVar,
    ProviderKind, ProviderOptions,
};
use nmt_protocol::remote::{RemoteDevicePlatform, RemotePushEnvironment, RemotePushKind};
use nmt_protocol::state::{AppPreferencesPatch, DesktopUiStatePatch, ThemePreference};
use nmt_protocol::trust::{RepoScriptFileDigest, WorkspaceTrustPolicy};
use nmt_protocol::workspace::{ChatKind, ChatLifecycle, ExternalChatSource, WorkspaceConfig};
use nmt_storage::blob_store::{BlobStore, MAX_IMAGE_BLOB_BYTES, sniff_image_media_type};
use nmt_storage::database::SqliteDatabase;
use nmt_storage::html_render_store::HtmlRenderStore;
use nmt_storage::migrations::CURRENT_SCHEMA_VERSION;
use nmt_storage::records::{
    ChatDeleteOptions, ChatListFilter, ChatRecord, ChatRecordPatch, ExternalChatCacheRecord,
    RemoteDeviceHandshakeUpdate, RemoteDevicePushUpdate, RepoScriptTrustRecord,
    StoredRemoteHostConfig, StoredRemotePairedDevice, TranscriptSliceFilter,
};
use nmt_storage::secret_cipher::{
    GLOBAL_SECRET_OWNER_ID, SecretCipher, load_or_create_secret_key, prepare_env_vars_for_storage,
    redact_env_vars_for_client, resolve_stored_env_vars,
};
use nmt_storage::theme_store::ThemeStore;
use rusqlite::Connection;
use serde_json::{Map, json};
use tempfile::tempdir;

#[test]
fn fresh_database_creates_schema_v13_and_all_seventeen_tables() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("niumaterm.sqlite");
    let db = SqliteDatabase::open(&db_path).unwrap();

    assert_eq!(db.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);

    db.shrink_memory().unwrap();

    let conn = Connection::open(&db_path).unwrap();

    let mut statement = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
        .unwrap();

    let tables: HashSet<String> = statement
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();

    let expected = [
        "workspaces",
        "providers",
        "provider_secrets",
        "provider_model_cache",
        "sessions",
        "deleted_sessions",
        "transcript_items",
        "session_drafts",
        "app_state",
        "mcp_servers",
        "external_session_cache",
        "repo_script_trust",
        "remote_host_config",
        "remote_paired_devices",
        "session_subagents",
        "subagent_transcript_items",
        "session_background_tasks",
    ];

    assert_eq!(tables.len(), expected.len());

    for table in expected {
        assert!(tables.contains(table), "missing table {table}");
    }
}

#[test]
fn opens_and_reads_genuine_v2_database_without_data_loss() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("v2-existing.sqlite");

    // Seed a database using raw v2 SQL and JSON payloads before opening via SqliteDatabase.
    {
        let db = SqliteDatabase::open(&db_path).unwrap();

        assert_eq!(db.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
    }

    let blob_id = "1".repeat(64);
    let render_id = "2".repeat(64);
    let conn = Connection::open(&db_path).unwrap();

    conn.execute_batch(&format!(
        "
        INSERT INTO workspaces (id, name, root_path, additional_dirs_json, trust_policy, default_provider_id, default_model, default_thought_level, sort_order, created_at_ms, updated_at_ms)
        VALUES ('ws-v2', 'Repo', '/tmp/repo', '[\"/tmp/extra\"]', 'agent-asks', 'claude', 'claude-sonnet', 'high', 0, 1000, 2000);

        INSERT INTO providers (id, driver, name, icon, accent_color, enabled, is_builtin, config_json, env_json, models_json, cache_ttl_json, sort_order, updated_at_ms)
        VALUES (
          'claude', 'claude', 'Claude Code', 'claude', '#f59e0b', 1, 1,
          '{{\"binaryPath\":\"claude\",\"configDir\":\"\",\"allowBypassPermissions\":false,\"extraArgs\":[],\"debugLog\":false}}',
          '[]', NULL, '{{\"mode\":\"5m\"}}', 0, 2000
        );

        INSERT INTO sessions (
          session_id, workspace_id, provider_id, driver, harness_id, external_session_id,
          cwd, title, lifecycle, session_kind, tab_order, last_model_id,
          usage_used_tokens, usage_window_tokens, plan_json, harness_meta_json,
          created_at_ms, updated_at_ms
        ) VALUES (
          'sess-v2', 'ws-v2', 'claude', 'claude', 'claude', 'ext-v2',
          '/tmp/repo', 'V2 Chat', 'open', 'main', 0, 'claude-sonnet',
          500, 200000,
          '[{{\"content\":\"Step 1\",\"status\":\"in_progress\"}}]',
          '{{\"imported\":true}}',
          1000, 3000
        );

        INSERT INTO transcript_items (session_id, seq, item_id, turn, kind, payload_json, created_at_ms)
        VALUES
          ('sess-v2', 0, 'u1', 1, 'user_message',
           '{{\"kind\":\"user_message\",\"id\":\"u1\",\"turn\":1,\"text\":\"Check image\",\"attachments\":[{{\"blobId\":\"{blob_id}\",\"mediaType\":\"image/png\",\"byteLength\":64}}],\"createdAtMs\":1100}}', 1100),
          ('sess-v2', 1, 't1', 1, 'tool_call',
           '{{\"kind\":\"tool_call\",\"id\":\"t1\",\"turn\":1,\"toolCallId\":\"tc-1\",\"name\":\"html_render\",\"title\":\"Chart\",\"toolKind\":\"other\",\"status\":\"completed\",\"locations\":[],\"htmlRender\":{{\"renderId\":\"{render_id}\",\"title\":\"Chart\",\"height\":300,\"byteLength\":128}},\"createdAtMs\":1200}}', 1200),
          ('sess-v2', 2, 'a1', 1, 'assistant_message',
           '{{\"kind\":\"assistant_message\",\"id\":\"a1\",\"turn\":1,\"text\":\"Here is your chart.\",\"streaming\":false,\"createdAtMs\":1300}}', 1300);

        INSERT INTO session_drafts (session_id, text, updated_at_ms)
        VALUES ('sess-v2', 'Follow-up draft', 3100);

        INSERT INTO app_state (key, value_json, updated_at_ms)
        VALUES
          ('preferences', '{{\"theme\":\"dark\",\"fontSize\":15}}', 3200),
          ('desktop_ui', '{{\"sidebarWidth\":310,\"activeSessionId\":\"sess-v2\"}}', 3200);
        "
    ))
    .unwrap();

    drop(conn);

    let db = SqliteDatabase::open(&db_path).unwrap();
    let workspaces = db.list_workspaces().unwrap();

    assert_eq!(workspaces.len(), 1);
    assert_eq!(
        workspaces[0].trust_policy,
        Some(WorkspaceTrustPolicy::AgentAsks)
    );
    assert_eq!(
        workspaces[0].default_model.as_deref(),
        Some("claude-sonnet")
    );

    let providers = db.list_providers().unwrap();

    assert_eq!(providers.len(), 1);
    assert_eq!(providers[0].kind(), ProviderKind::Claude);
    assert_eq!(
        providers[0].prompt_cache_ttl,
        Some(PromptCacheTtl::FiveMinutes)
    );

    let chat = db.get_chat(&ChatId::from("sess-v2")).unwrap().unwrap();

    assert_eq!(chat.title, "V2 Chat");
    assert_eq!(
        chat.usage,
        Some(ContextUsage {
            used_tokens: 500,
            window_tokens: 200000
        })
    );
    assert_eq!(chat.plan.len(), 1);

    let outline = db
        .get_conversation_outline(&ChatId::from("sess-v2"))
        .unwrap()
        .unwrap();

    assert_eq!(outline.total_items, 3);
    assert_eq!(outline.entries.len(), 1);
    assert_eq!(outline.entries[0].user_preview, "Check image");
    assert_eq!(
        outline.entries[0].assistant_preview.as_deref(),
        Some("Here is your chart.")
    );

    assert!(
        db.list_referenced_blob_ids()
            .unwrap()
            .contains(&BlobId::from(blob_id))
    );
    assert!(
        db.list_referenced_html_render_ids()
            .unwrap()
            .contains(&HtmlRenderId::from(render_id))
    );

    let app_state = db.get_persisted_app_state().unwrap();

    assert_eq!(app_state.preferences.theme, ThemePreference::Dark);
    assert_eq!(app_state.preferences.font_size, 15.0);
    assert_eq!(app_state.desktop_ui.sidebar_width, 310);
    assert_eq!(
        app_state.desktop_ui.active_chat_id,
        Some(ChatId::from("sess-v2"))
    );
    assert_eq!(
        app_state
            .drafts
            .get(&ChatId::from("sess-v2"))
            .map(String::as_str),
        Some("Follow-up draft")
    );
}

#[test]
fn migrates_legacy_v3_database_up_to_v13() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("legacy-v3.sqlite");

    {
        let conn = Connection::open(&db_path).unwrap();

        conn.execute_batch(
            "
            CREATE TABLE workspaces (
              id TEXT PRIMARY KEY,
              name TEXT NOT NULL,
              root_path TEXT NOT NULL UNIQUE,
              additional_dirs_json TEXT NOT NULL DEFAULT '[]',
              sort_order INTEGER NOT NULL DEFAULT 0,
              created_at_ms INTEGER NOT NULL,
              updated_at_ms INTEGER NOT NULL
            );
            CREATE TABLE sessions (
              session_id TEXT PRIMARY KEY,
              workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
              harness_id TEXT NOT NULL,
              external_session_id TEXT NOT NULL,
              cwd TEXT NOT NULL,
              title TEXT NOT NULL DEFAULT '',
              lifecycle TEXT NOT NULL DEFAULT 'open',
              tab_order INTEGER NOT NULL DEFAULT 0,
              last_mode_id TEXT,
              last_model_id TEXT,
              last_thought_level TEXT,
              usage_used_tokens INTEGER,
              usage_window_tokens INTEGER,
              plan_json TEXT,
              harness_meta_json TEXT NOT NULL DEFAULT '{}',
              created_at_ms INTEGER NOT NULL,
              updated_at_ms INTEGER NOT NULL,
              archived_at_ms INTEGER
            );
            CREATE TABLE deleted_sessions (
              harness_id TEXT NOT NULL,
              external_session_id TEXT NOT NULL,
              session_id TEXT NOT NULL,
              deleted_at_ms INTEGER NOT NULL,
              PRIMARY KEY (harness_id, external_session_id)
            );
            CREATE TABLE transcript_items (
              session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
              seq INTEGER NOT NULL,
              item_id TEXT NOT NULL,
              turn INTEGER NOT NULL,
              kind TEXT NOT NULL,
              payload_json TEXT NOT NULL,
              created_at_ms INTEGER NOT NULL,
              PRIMARY KEY (session_id, seq),
              UNIQUE (session_id, item_id)
            );
            CREATE TABLE session_drafts (
              session_id TEXT PRIMARY KEY REFERENCES sessions(session_id) ON DELETE CASCADE,
              text TEXT NOT NULL,
              updated_at_ms INTEGER NOT NULL
            );
            CREATE TABLE app_state (
              key TEXT PRIMARY KEY,
              value_json TEXT NOT NULL,
              updated_at_ms INTEGER NOT NULL
            );
            CREATE TABLE mcp_servers (
              id TEXT PRIMARY KEY,
              name TEXT NOT NULL,
              scope TEXT NOT NULL,
              workspace_id TEXT REFERENCES workspaces(id) ON DELETE CASCADE,
              transport TEXT NOT NULL,
              config_json TEXT NOT NULL,
              enabled INTEGER NOT NULL DEFAULT 1,
              updated_at_ms INTEGER NOT NULL
            );
            INSERT INTO workspaces (id, name, root_path, sort_order, created_at_ms, updated_at_ms)
            VALUES ('ws-old', 'Old', '/tmp/old', 0, 100, 100);
            PRAGMA user_version = 3;
            ",
        )
        .unwrap();
    }

    let db = SqliteDatabase::open(&db_path).unwrap();

    assert_eq!(db.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);

    let workspaces = db.list_workspaces().unwrap();

    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0].id, WorkspaceId::from("ws-old"));
}

#[test]
fn crud_fork_subagent_background_task_remote_and_cache_operations() {
    let db = SqliteDatabase::open_in_memory().unwrap();

    let ws_a = WorkspaceConfig {
        id: WorkspaceId::from("ws-a"),
        name: "Alpha".to_string(),
        root_path: "/tmp/alpha".to_string(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: Some(ProviderId::from("claude")),
        default_model: Some("claude-opus".to_string()),
        default_thought_level: Some("medium".to_string()),
        created_at_ms: 100,
        updated_at_ms: 100,
    };

    let ws_b = WorkspaceConfig {
        id: WorkspaceId::from("ws-b"),
        name: "Beta".to_string(),
        root_path: "/tmp/beta".to_string(),
        additional_dirs: Vec::new(),
        trust_policy: Some(WorkspaceTrustPolicy::AgentAsks),
        default_provider_id: None,
        default_model: None,
        default_thought_level: None,
        created_at_ms: 200,
        updated_at_ms: 200,
    };

    db.upsert_workspace(&ws_a, None).unwrap();
    db.upsert_workspace(&ws_b, None).unwrap();

    db.reorder_workspaces(&[ws_b.id.clone(), ws_a.id.clone()])
        .unwrap();

    assert_eq!(db.list_workspaces().unwrap()[0].id, ws_b.id);

    let trust = RepoScriptTrustRecord {
        workspace_id: ws_a.id.clone(),
        target_key: "claude".to_string(),
        latest_hash: Some("hash-1".to_string()),
        previous_hashes: vec!["hash-0".to_string()],
        always_trust: false,
        approved_files: vec![RepoScriptFileDigest {
            display_path: ".claude/settings.json".to_string(),
            sha256: "abc".to_string(),
        }],
        approved_at_ms: 150,
        updated_at_ms: 160,
    };

    db.upsert_repo_script_trust(&trust).unwrap();

    assert_eq!(
        db.get_repo_script_trust(&ws_a.id, "claude").unwrap(),
        Some(trust)
    );
    assert_eq!(db.list_repo_script_trusts(Some("claude")).unwrap().len(), 1);

    let provider = ProviderConfig {
        id: ProviderId::from("claude"),
        name: "Claude".to_string(),
        icon: "claude".to_string(),
        accent_color: Some("#f59e0b".to_string()),
        enabled: true,
        is_builtin: true,
        options: ProviderOptions::Claude(ClaudeProviderOptions {
            binary_path: "claude".to_string(),
            config_dir: String::new(),
            allow_bypass_permissions: false,
            extra_args: Vec::new(),
            debug_log: false,
        }),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: Some(PromptCacheTtl::OneHour),
        sort_order: 0,
    };

    db.upsert_provider(&provider, 100).unwrap();

    db.set_provider_model_cache(
        &provider.id,
        &[DiscoveredProviderModel {
            slug: "claude-opus".to_string(),
            name: "Claude Opus".to_string(),
            description: None,
            is_default: Some(true),
            options: None,
        }],
        100,
    )
    .unwrap();

    assert_eq!(
        db.list_provider_model_caches()
            .unwrap()
            .get(&provider.id)
            .unwrap()
            .len(),
        1
    );

    let mcp = McpServerConfig {
        id: McpServerId::from("mcp-1"),
        name: "GitHub".to_string(),
        scope: McpServerScope::Global,
        workspace_id: None,
        enabled: true,
        updated_at_ms: 100,
        transport: McpTransportConfig::Http {
            url: "https://mcp.example.com".to_string(),
            headers: vec![McpKeyValueEntry {
                name: "Authorization".to_string(),
                value: "Bearer x".to_string(),
            }],
        },
    };

    db.upsert_mcp_server(&mcp).unwrap();

    assert_eq!(db.list_mcp_servers().unwrap(), vec![mcp.clone()]);

    let chat_id = ChatId::from("chat-1");

    let chat = ChatRecord {
        chat_id: chat_id.clone(),
        workspace_id: ws_a.id.clone(),
        provider_id: provider.id.clone(),
        provider_kind: ProviderKind::Claude,
        backend_id: "claude".to_string(),
        external_chat_id: ExternalChatId::from("ext-1"),
        cwd: "/tmp/alpha".to_string(),
        title: "Initial".to_string(),
        lifecycle: ChatLifecycle::Open,
        hibernated: false,
        chat_kind: ChatKind::Main,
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
        backend_meta: Map::new(),
        created_at_ms: 100,
        updated_at_ms: 100,
        archived_at_ms: None,
    };

    db.upsert_chat(&chat).unwrap();

    let updated = db
        .update_chat(
            &chat_id,
            &ChatRecordPatch {
                title: Some("Renamed".to_string()),
                plan: Some(vec![PlanStep {
                    content: "Build storage".to_string(),
                    status: PlanStepStatus::Completed,
                    priority: None,
                }]),
                updated_at_ms: Some(250),
                ..ChatRecordPatch::default()
            },
        )
        .unwrap()
        .unwrap();

    assert_eq!(updated.title, "Renamed");
    assert_eq!(updated.plan.len(), 1);
    assert_eq!(db.list_chats(&ChatListFilter::default()).unwrap().len(), 1);

    let sub_id = SubagentId::from("sub-1");
    let bg_id = BackgroundTaskId::from("bg-1");
    let blob_id = BlobId::from("a".repeat(64));
    let render_id = HtmlRenderId::from("b".repeat(64));

    let transcript = vec![
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("m1"),
            turn: 1,
            text: "Start work".to_string(),
            attachments: vec![BlobRef {
                blob_id: blob_id.clone(),
                media_type: "image/png".to_string(),
                byte_length: 10,
            }],
            references: None,
            created_at_ms: 110,
        })),
        TranscriptItem::Subagent(Box::new(SubagentItem {
            id: TranscriptItemId::from("m2"),
            turn: 1,
            subagent_id: sub_id.clone(),
            parent_subagent_id: None,
            group_id: "g1".to_string(),
            label: "Explorer".to_string(),
            agent_type: Some("research".to_string()),
            model: None,
            effort: None,
            status: SubagentStatus::Completed,
            started_at_ms: 115,
            settled_at_ms: Some(125),
            tokens: Some(420),
            current_operation: None,
            last_message: Some("Found it".to_string()),
            can_stop: Some(false),
            has_transcript: Some(true),
            created_at_ms: 115,
        })),
        TranscriptItem::BackgroundTask(Box::new(BackgroundTaskItem {
            id: TranscriptItemId::from("m3"),
            turn: 1,
            task_id: bg_id.clone(),
            group_id: "g2".to_string(),
            task_kind: BackgroundTaskKind::Command,
            label: "cargo test".to_string(),
            command: Some("cargo test".to_string()),
            cwd: Some("/tmp/alpha".to_string()),
            status: BackgroundTaskStatus::Completed,
            started_at_ms: 116,
            settled_at_ms: Some(126),
            duration_ms: Some(10),
            exit_code: Some(0),
            progress: None,
            summary: Some("ok".to_string()),
            error: None,
            output_preview: None,
            output_file: None,
            resource_links: None,
            parent_tool_call_id: None,
            parent_subagent_id: None,
            can_stop: Some(false),
            has_output: Some(true),
            created_at_ms: 116,
        })),
        TranscriptItem::ToolCall(Box::new(ToolCallItem {
            id: TranscriptItemId::from("m4"),
            turn: 1,
            tool_call_id: ToolCallId::from("tc-1"),
            name: "html_render".to_string(),
            title: "Plot".to_string(),
            tool_kind: ToolCallKind::Other,
            status: ToolCallStatus::Completed,
            locations: Vec::new(),
            diffs: None,
            images: None,
            html_render: Some(HtmlRenderRef {
                render_id: render_id.clone(),
                title: "Plot".to_string(),
                height: 300,
                byte_length: 99,
            }),
            output_text: None,
            exit_code: Some(0),
            created_at_ms: 120,
        })),
        TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from("m5"),
            turn: 1,
            text: "All done.".to_string(),
            images: None,
            streaming: true,
            created_at_ms: 130,
        })),
    ];

    db.replace_transcript(&chat_id, &transcript).unwrap();

    // Streaming flags are stripped on storage.
    let tail = db.get_transcript_tail(&chat_id, 2).unwrap();

    assert_eq!(tail.total_items, 5);
    assert_eq!(tail.start_index, 3);
    assert_eq!(tail.end_index, 5);
    assert!(matches!(&tail.items[1], TranscriptItem::AssistantMessage(msg) if !msg.streaming));

    let page = db.get_transcript_page(&chat_id, 3, 2).unwrap();

    assert_eq!(page.start_index, 1);
    assert_eq!(page.end_index, 3);

    let slice = db
        .get_transcript_slice(
            &chat_id,
            &TranscriptSliceFilter {
                max_turn: None,
                through_item_id: Some(TranscriptItemId::from("m3")),
            },
        )
        .unwrap();

    assert_eq!(slice.max_seq, 2);
    assert_eq!(slice.items.len(), 3);

    let sub_summary = SubagentSummary {
        subagent_id: sub_id.clone(),
        parent_subagent_id: None,
        group_id: "g1".to_string(),
        turn: 1,
        label: "Explorer".to_string(),
        agent_type: Some("research".to_string()),
        model: None,
        effort: None,
        status: SubagentStatus::Completed,
        started_at_ms: 115,
        settled_at_ms: Some(125),
        tokens: Some(420),
        current_operation: None,
        can_stop: Some(false),
        has_transcript: Some(true),
    };

    db.upsert_chat_subagent(&chat_id, &sub_summary, Some("Found it"), Some(125))
        .unwrap();

    db.upsert_subagent_item(&chat_id, &sub_id, 0, &transcript[4])
        .unwrap();

    let bg_task = BackgroundTask {
        task_id: bg_id.clone(),
        group_id: "g2".to_string(),
        turn: 1,
        task_kind: BackgroundTaskKind::Command,
        label: "cargo test".to_string(),
        command: Some("cargo test".to_string()),
        cwd: Some("/tmp/alpha".to_string()),
        status: BackgroundTaskStatus::Completed,
        started_at_ms: 116,
        settled_at_ms: Some(126),
        duration_ms: Some(10),
        exit_code: Some(0),
        progress: None,
        summary: Some("ok".to_string()),
        error: None,
        output_preview: None,
        output_file: None,
        resource_links: None,
        parent_tool_call_id: None,
        parent_subagent_id: None,
        can_stop: Some(false),
        has_output: Some(true),
    };

    db.upsert_chat_background_task(&chat_id, &bg_task, Some(126))
        .unwrap();

    let fork_id = ChatId::from("chat-side-1");

    let mut fork_record = updated.clone();

    fork_record.chat_id = fork_id.clone();
    fork_record.chat_kind = ChatKind::Side;
    fork_record.parent_chat_id = Some(chat_id.clone());
    fork_record.external_chat_id = ExternalChatId::from("ext-side-1");

    let copied = db.fork_chat_record(&fork_record, &chat_id, 2).unwrap();

    assert_eq!(copied, 3);
    assert_eq!(db.list_chat_subagents(&fork_id).unwrap().len(), 1);
    assert_eq!(db.list_chat_background_tasks(&fork_id).unwrap().len(), 1);

    let new_sub_id = SubagentId::from("sub-rebound");

    db.rebind_subagent_id(&chat_id, &sub_id, &new_sub_id)
        .unwrap();

    assert_eq!(
        db.list_chat_subagents(&chat_id).unwrap()[0]
            .summary
            .subagent_id,
        new_sub_id
    );
    assert_eq!(
        db.get_subagent_tail(&chat_id, &new_sub_id, 10)
            .unwrap()
            .total_items,
        1
    );

    db.set_draft(&chat_id, "draft text", 300).unwrap();

    assert_eq!(
        db.get_all_drafts()
            .unwrap()
            .get(&chat_id)
            .map(String::as_str),
        Some("draft text")
    );

    db.set_draft(&chat_id, "", 301).unwrap();

    assert!(db.get_all_drafts().unwrap().is_empty());

    let patched = db
        .patch_persisted_app_state(
            Some(AppPreferencesPatch {
                theme: Some(ThemePreference::Dark),
                ..AppPreferencesPatch::default()
            }),
            Some(DesktopUiStatePatch {
                active_chat_id: Some(Some(chat_id.clone())),
                ..DesktopUiStatePatch::default()
            }),
            400,
        )
        .unwrap();

    assert_eq!(patched.preferences.theme, ThemePreference::Dark);
    assert_eq!(patched.desktop_ui.active_chat_id, Some(chat_id.clone()));

    let cache_record = ExternalChatCacheRecord {
        file_path: "/tmp/ext.jsonl".to_string(),
        source: ExternalChatSource::Claude,
        backend_id: "claude".to_string(),
        external_chat_id: ExternalChatId::from("ext-cache-1"),
        mtime_ms: 500,
        size_bytes: 1024,
        cwd: Some("/tmp/alpha".to_string()),
        title: "External".to_string(),
        preview_snippet: Some("hi".to_string()),
        message_count: 2,
        created_at_ms: 400,
        updated_at_ms: 500,
        skipped: false,
        cached_at_ms: 501,
    };

    db.upsert_external_chat_cache(slice::from_ref(&cache_record))
        .unwrap();

    assert_eq!(
        db.find_external_chat_cache_by_external_id("claude", &cache_record.external_chat_id)
            .unwrap(),
        Some(cache_record)
    );

    let host_cfg = StoredRemoteHostConfig {
        enabled: true,
        device_name: "MacBook".to_string(),
        lan_enabled: true,
        lan_port: 47470,
        relay_url: Some("https://relay.example.com".to_string()),
        relay_access_key_enc: Some(vec![1, 2, 3]),
        relay_host_token_enc: None,
        device_private_key_enc: vec![4, 5, 6],
        device_public_key_b64: "pub-key".to_string(),
        updated_at_ms: 600,
    };

    db.upsert_remote_host_config(&host_cfg).unwrap();

    assert_eq!(db.get_remote_host_config().unwrap(), Some(host_cfg));

    let device_id = DeviceId::from("0123456789abcdef");

    let device = StoredRemotePairedDevice {
        device_id: device_id.clone(),
        public_key_b64: "client-pub".to_string(),
        name: "iPhone".to_string(),
        platform: RemoteDevicePlatform::Ios,
        app_version: "1.0.0".to_string(),
        paired_at_ms: 600,
        last_seen_at_ms: 600,
        last_hello_ms: 600,
        push_endpoint: None,
        push_token: None,
        push_environment: None,
        push_key_enc: None,
        push_kinds: Vec::new(),
    };

    db.upsert_remote_paired_device(&device).unwrap();

    assert!(
        db.update_remote_paired_device_handshake(&RemoteDeviceHandshakeUpdate {
            device_id: device_id.clone(),
            name: "iPhone Pro".to_string(),
            platform: RemoteDevicePlatform::Ios,
            app_version: "1.1.0".to_string(),
            last_seen_at_ms: 700,
            last_hello_ms: 700,
        })
        .unwrap()
    );
    assert!(
        db.update_remote_paired_device_push(&RemoteDevicePushUpdate {
            device_id: device_id.clone(),
            push_endpoint: Some("https://push.example.com".to_string()),
            push_token: Some("a".repeat(64)),
            push_environment: Some(RemotePushEnvironment::Production),
            push_key_enc: Some(vec![7, 8]),
            push_kinds: vec![RemotePushKind::ApprovalNeeded],
        })
        .unwrap()
    );

    let loaded_device = db
        .find_remote_paired_device_by_public_key("client-pub")
        .unwrap()
        .unwrap();

    assert_eq!(loaded_device.name, "iPhone Pro");
    assert_eq!(
        loaded_device.push_kinds,
        vec![RemotePushKind::ApprovalNeeded]
    );

    assert!(
        db.delete_chat(&chat_id, &ChatDeleteOptions::default())
            .unwrap()
    );
    assert!(
        db.is_chat_deleted("claude", &ExternalChatId::from("ext-1"))
            .unwrap()
    );
    assert_eq!(db.get_storage_stats().unwrap().deleted_tombstone_count, 1);

    db.clear_deleted_tombstone("claude", &ExternalChatId::from("ext-1"))
        .unwrap();

    assert!(
        !db.is_chat_deleted("claude", &ExternalChatId::from("ext-1"))
            .unwrap()
    );
}

#[test]
fn secret_cipher_matches_v2_layout_and_handles_env_secrets() {
    let dir = tempdir().unwrap();
    let key_path = dir.path().join("secrets.key");
    let key = load_or_create_secret_key(&key_path).unwrap();

    assert_eq!(load_or_create_secret_key(&key_path).unwrap(), key);

    let cipher = SecretCipher::new(&key);
    let encrypted = cipher.encrypt("sk-secret-value").unwrap();

    // [version=1 (1B) | iv (12B) | tag (16B) | ciphertext]
    assert_eq!(encrypted[0], 1);
    assert_eq!(encrypted.len(), 1 + 12 + 16 + "sk-secret-value".len());
    assert_eq!(
        cipher.decrypt(&encrypted).as_deref(),
        Some("sk-secret-value")
    );

    // Decrypt a Node.js crypto AES-256-GCM payload from v2.
    let node_key = [0x42u8; 32];
    let node_cipher = SecretCipher::new(&node_key);

    let node_payload = hex::decode(
        "0111111111111111111111111199316d13d5e4f388ecf3afef96b4abccc555067601a9e3534ef3169a10e597e74041",
    )
    .unwrap();

    assert_eq!(
        node_cipher.decrypt(&node_payload).as_deref(),
        Some("v2-electron-secret")
    );

    // Corrupt auth tag must fail authentication.
    let mut tampered = encrypted.clone();

    tampered[15] ^= 0xff;

    assert_eq!(cipher.decrypt(&tampered), None);
    assert_eq!(cipher.decrypt(&[2, 0, 0]), None);

    let submitted = vec![
        ProviderEnvVar {
            id: "1".to_string(),
            name: "API_KEY".to_string(),
            value: "top-secret".to_string(),
            enabled: true,
            sensitive: true,
            unset: None,
            redacted: None,
        },
        ProviderEnvVar {
            id: "2".to_string(),
            name: "HTTP_PROXY".to_string(),
            value: "http://127.0.0.1:7890".to_string(),
            enabled: true,
            sensitive: false,
            unset: None,
            redacted: None,
        },
    ];

    let existing = BTreeMap::new();
    let prepared = prepare_env_vars_for_storage(&submitted, &existing, &cipher).unwrap();

    assert_eq!(prepared.sanitized_env[0].value, "");
    assert_eq!(prepared.sanitized_env[0].redacted, Some(true));
    assert!(prepared.encrypted_secrets.contains_key("API_KEY"));

    let redacted = redact_env_vars_for_client(&prepared.sanitized_env, &prepared.encrypted_secrets);

    assert_eq!(redacted[0].redacted, Some(true));

    let resolved = resolve_stored_env_vars(
        &prepared.sanitized_env,
        &prepared.encrypted_secrets,
        &cipher,
    );

    assert_eq!(resolved.len(), 2);
    assert_eq!(resolved[0].name, "API_KEY");
    assert_eq!(resolved[0].value, "top-secret");

    let db = SqliteDatabase::open_in_memory().unwrap();

    db.replace_provider_secrets(GLOBAL_SECRET_OWNER_ID, &prepared.encrypted_secrets, 100)
        .unwrap();

    let loaded = db.list_provider_secrets(GLOBAL_SECRET_OWNER_ID).unwrap();

    assert_eq!(
        cipher.decrypt(loaded.get("API_KEY").unwrap()).as_deref(),
        Some("top-secret")
    );
}

#[test]
fn file_stores_support_atomic_put_get_and_orphan_pruning() {
    let dir = tempdir().unwrap();

    // BlobStore
    let blobs = BlobStore::open(dir.path().join("blobs")).unwrap();
    let png = b"\x89PNG\r\n\x1a\nfake-png-payload";

    assert_eq!(sniff_image_media_type(png), Some("image/png"));

    let ref_one = blobs.put_at(png, "image/png", 100).unwrap();
    let ref_two = blobs.put_at(b"GIF89a-payload", "image/gif", 100).unwrap();

    assert!(blobs.has(&ref_one.blob_id));
    assert_eq!(blobs.get(&ref_one.blob_id).unwrap().bytes, png);
    assert_eq!(blobs.get_stats().count, 2);
    assert!(
        blobs
            .put(&vec![0u8; MAX_IMAGE_BLOB_BYTES + 1], "image/png")
            .is_err()
    );

    let mut kept_blobs = HashSet::new();

    kept_blobs.insert(ref_one.blob_id.clone());

    let pruned = blobs.prune_unreferenced_at(&kept_blobs, 50, 200);

    assert_eq!(pruned.pruned_count, 1);
    assert!(!blobs.has(&ref_two.blob_id));
    assert!(blobs.has(&ref_one.blob_id));

    // HtmlRenderStore
    let renders = HtmlRenderStore::open(dir.path().join("html-renders")).unwrap();
    let html_one = renders.put("<h1>Hello</h1>").unwrap();
    let html_two = renders.put("<h1>Old</h1>").unwrap();

    assert_eq!(
        renders.get(&html_one.render_id).unwrap().html,
        "<h1>Hello</h1>"
    );

    let mut kept_renders = HashSet::new();

    kept_renders.insert(html_one.render_id.clone());

    let pruned_html = renders.prune_unreferenced(&kept_renders, 0);

    assert_eq!(pruned_html.pruned_count, 1);
    assert!(!renders.has(&html_two.render_id));

    // ThemeStore
    let themes = ThemeStore::open(dir.path().join("themes"));

    let custom_json = json!({
        "name": "Sunset",
        "appearance": "dark",
        "colors": {
            "bgApp": "#1b141a",
            "bgSidebar": "#140e13",
            "bgPanel": "#241b22",
            "fgPrimary": "#f6eef4",
            "accent": "#f97316"
        }
    })
    .to_string();

    let imported = themes.import_custom_theme(&custom_json).unwrap();

    assert_eq!(imported.theme.id, ThemeId::from("sunset"));
    assert_eq!(imported.themes.len(), 1);
    assert!(
        themes
            .delete_custom_theme(&ThemeId::from("default"))
            .is_err()
    );

    let deleted = themes
        .delete_custom_theme(&ThemeId::from("sunset"))
        .unwrap();

    assert!(deleted.deleted);
    assert!(deleted.themes.is_empty());
}

#[test]
fn migrates_v13_sessions_table_and_persists_hibernated_flag() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("legacy-v13.sqlite");

    // Create a fresh DB, then drop `hibernated` and wind user_version back to 13
    // to simulate upgrading an existing v13 database.
    {
        let _db = SqliteDatabase::open(&db_path).unwrap();
    }

    {
        let conn = Connection::open(&db_path).unwrap();

        conn.execute_batch(
            "
            INSERT INTO workspaces (id, name, root_path, created_at_ms, updated_at_ms)
            VALUES ('ws-h', 'HibWs', '/tmp/hib-ws', 100, 100);

            INSERT INTO sessions (
              session_id, workspace_id, provider_id, driver, harness_id, external_session_id,
              cwd, title, lifecycle, session_kind, tab_order, harness_meta_json,
              created_at_ms, updated_at_ms
            ) VALUES (
              'chat-h', 'ws-h', 'claude', 'claude', 'claude', 'ext-h',
              '/tmp/hib-ws', 'Pre-v14 chat', 'open', 'main', 0, '{}', 100, 100
            );

            ALTER TABLE sessions DROP COLUMN hibernated;
            PRAGMA user_version = 13;
            ",
        )
        .unwrap();
    }

    let db = SqliteDatabase::open(&db_path).unwrap();

    assert_eq!(db.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);

    let chat_id = ChatId::from("chat-h");

    let loaded = db
        .get_chat(&chat_id)
        .unwrap()
        .expect("migrated chat exists");

    assert!(!loaded.hibernated);

    let hibernated = db
        .update_chat(
            &chat_id,
            &ChatRecordPatch {
                hibernated: Some(true),
                ..ChatRecordPatch::default()
            },
        )
        .unwrap()
        .expect("updated chat");

    assert!(hibernated.hibernated);

    drop(db);

    let reopened = SqliteDatabase::open(&db_path).unwrap();

    let persisted = reopened
        .get_chat(&chat_id)
        .unwrap()
        .expect("reloaded hibernated chat");

    assert!(persisted.hibernated);

    let closed = reopened.close_chat_tab(&chat_id, 200).unwrap().unwrap();

    assert!(!closed.hibernated);
}
