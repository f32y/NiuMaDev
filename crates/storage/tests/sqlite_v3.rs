use std::collections::{BTreeMap, HashSet};
use std::slice;

use nmd_base::id::{
    BackgroundTaskId, BlobId, ChatId, DeviceId, ExternalChatId, HtmlRenderId, McpServerId,
    ProviderId, SubagentId, TerminalId, TerminalProfileId, ToolCallId, TranscriptItemId,
    WorkspaceId,
};
use nmd_protocol::chat::{
    AssistantMessageItem, BackgroundTask, BackgroundTaskItem, BackgroundTaskStatus,
    BackgroundTaskType, BlobRef, ChatBackendMeta, ChatTurnMetrics, ContextUsage, FileReference,
    FileReferenceType, HtmlRenderRef, PendingNativeFork, PlanStep, PlanStepPriority,
    PlanStepStatus, StoredComposerDraft, SubagentItem, SubagentStatus, SubagentSummary,
    ToolCallItem, ToolCallStatus, ToolCallType, TranscriptItem, TurnCheckpointRecord,
    UserMessageItem,
};
use nmd_protocol::provider::{DiscoveredProviderModel, ProviderType};
use nmd_protocol::remote::{RemoteDevicePlatform, RemotePushEnvironment, RemotePushType};
use nmd_protocol::trust::{RepoScriptFileDigest, WorkspaceTrustPolicy};
use nmd_protocol::workspace::{ChatLifecycle, ChatType, ExternalChatSource, WorkspaceType};
use nmd_storage::mcp::{
    McpKeyValueEntry, McpManagedLaunch, McpServerConfig, McpServerScope, McpTransportConfig,
};
use nmd_storage::preferences::{LocalePreference, ThemePreference, create_default_preferences};
use nmd_storage::provider::{
    ClaudeProviderOptions, CodexProviderOptions, ModelThoughtLevelSpec, ModelThoughtLevelsPolicy,
    PromptCacheTtl, ProviderConfig, ProviderEnvVar, ProviderModelSettings, ProviderOptions,
    ThoughtLevelOption,
};
use nmd_storage::records::{
    ChatDeleteOptions, ChatListFilter, ChatRecord, ChatRecordPatch, ExternalChatCacheRecord,
    RemoteDeviceHandshakeUpdate, RemoteDevicePushUpdate, RepoScriptTrustRecord,
    StoredRemoteHostConfig, StoredRemotePairedDevice, StoredWebTransportCert, TerminalPlacement,
    TerminalRecord, WorkspaceConfig,
};
use nmd_storage::secret_cipher::SecretCipher;
use nmd_storage::{CURRENT_SCHEMA_VERSION, Database, StorageError};
use rusqlite::Connection;
use serde_json::json;
use tempfile::tempdir;

fn make_claude_provider(id: &str) -> ProviderConfig {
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

fn make_workspace(id: &str, path: &str, default_provider: Option<&str>) -> WorkspaceConfig {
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

fn make_chat(id: &str, ws_id: &str, provider_id: Option<&str>) -> ChatRecord {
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

#[test]
fn rejects_legacy_unversioned_database_and_initializes_v3_file_db() {
    let dir = tempdir().expect("temp dir");
    let legacy_path = dir.path().join("legacy.db");

    {
        let conn = Connection::open(&legacy_path).expect("open raw sqlite");

        conn.execute_batch("CREATE TABLE sessions (session_id TEXT PRIMARY KEY);")
            .expect("seed legacy table");
    }

    let err = Database::open(&legacy_path)
        .err()
        .expect("must reject legacy db");

    assert!(matches!(err, StorageError::SchemaMismatch(_)));

    let fresh_path = dir.path().join("v3.db");

    let (db, version) = Database::open_and_hydrate(&fresh_path, |tx| tx.read().schema_version())
        .expect("open fresh v3 db");

    assert_eq!(version, CURRENT_SCHEMA_VERSION);

    drop(db);

    let raw = Connection::open(&fresh_path).expect("inspect fresh db");

    let auto_vacuum: i64 = raw
        .pragma_query_value(None, "auto_vacuum", |row| row.get(0))
        .unwrap();

    // 2 = INCREMENTAL
    assert_eq!(auto_vacuum, 2);
}

#[test]
fn provider_deletion_cascades_secrets_and_nulls_workspace_and_chat_refs() {
    let _ = Database::open_in_memory_and_hydrate(|db| {
        let cipher = SecretCipher::ephemeral();

        let mut provider = make_claude_provider("claude-custom");

        provider.env = vec![ProviderEnvVar {
            id: "env-1".to_string(),
            name: "ANTHROPIC_API_KEY".to_string(),
            value: "sk-ant-secret".to_string(),
            enabled: true,
            sensitive: true,
            unset: None,
            redacted: None,
        }];

        let saved = db
            .save_provider_with_secrets(&provider, &cipher, 100)
            .unwrap();

        provider = saved.sanitized;

        db.set_provider_model_cache(
            &provider.id,
            &[DiscoveredProviderModel {
                slug: "claude-opus-4-6".to_string(),
                name: "Opus 4.6".to_string(),
                description: None,
                is_default: Some(true),
                options: None,
            }],
            100,
        )
        .unwrap();

        let single_cached = db
            .read()
            .get_provider_model_cache(&provider.id)
            .unwrap()
            .expect("cached models for provider");

        assert_eq!(single_cached.len(), 1);
        assert_eq!(single_cached[0].slug, "claude-opus-4-6");
        assert!(
            db.read()
                .get_provider_model_cache(&ProviderId::from("missing-provider"))
                .unwrap()
                .is_none()
        );

        // Verify secret decryption with matching AAD succeeds.
        let resolved = db
            .read()
            .resolve_provider_secrets(&provider, &cipher)
            .unwrap();

        assert_eq!(resolved.env_vars.len(), 1);
        assert_eq!(resolved.env_vars[0].value, "sk-ant-secret");
        assert!(!resolved.env_vars[0].unreadable_secret);

        let ws = make_workspace("ws-1", "/repo/one", Some("claude-custom"));

        db.upsert_workspace(&ws, None).unwrap();

        let chat = make_chat("chat-1", "ws-1", Some("claude-custom"));

        db.upsert_chat(&chat).unwrap();

        // Deleting provider cascades provider_secrets + provider_model_cache
        // and sets workspaces.default_provider_id + chats.provider_id to NULL.
        assert!(db.delete_provider(&provider.id).unwrap());
        assert!(
            db.read()
                .resolve_provider_secrets(&provider, &cipher)
                .unwrap()
                .env_vars
                .is_empty()
        );
        assert!(db.read().list_provider_model_caches().unwrap().is_empty());
        assert!(
            db.read()
                .get_provider_model_cache(&provider.id)
                .unwrap()
                .is_none()
        );

        let ws_after = db.read().get_workspace(&ws.id).unwrap().unwrap();
        let chat_after = db.read().get_chat(&chat.chat_id).unwrap().unwrap();

        assert_eq!(ws_after.default_provider_id, None);
        assert_eq!(chat_after.provider_id, None);

        Ok(())
    })
    .unwrap();
}

#[test]
fn global_secrets_are_stored_separately_and_bound_with_global_aad() {
    let _ = Database::open_in_memory_and_hydrate(|db| {
        let cipher = SecretCipher::ephemeral();

        let submitted = vec![ProviderEnvVar {
            id: "g-1".to_string(),
            name: "GLOBAL_TOKEN".to_string(),
            value: "tok-999".to_string(),
            enabled: true,
            sensitive: true,
            unset: None,
            redacted: None,
        }];

        let redacted = db
            .save_global_env_with_secrets(&submitted, &cipher, 100)
            .unwrap();

        assert_eq!(redacted.len(), 1);
        assert!(redacted[0].value.is_empty());
        assert_eq!(redacted[0].redacted, Some(true));

        let resolved = db.read().resolve_global_env(&cipher).unwrap();

        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].value, "tok-999");

        // Decryption with a different key must fail cleanly as unreadable_secret.
        let wrong_cipher = SecretCipher::ephemeral();
        let wrong_resolved = db.read().resolve_global_env(&wrong_cipher).unwrap();

        assert!(wrong_resolved[0].unreadable_secret);

        Ok(())
    })
    .unwrap();
}

#[test]
fn mcp_servers_encrypt_headers_and_env_at_rest_and_enforce_constraints() {
    let dir = tempdir().expect("temp dir");
    let db_path = dir.path().join("mcp.sqlite");
    let cipher = SecretCipher::ephemeral();
    let ws = make_workspace("ws-mcp", "/repo/mcp", None);

    let http_server = McpServerConfig {
        id: McpServerId::from("mcp-http"),
        name: "Linear".to_string(),
        scope: McpServerScope::Global,
        workspace_id: None,
        enabled: true,
        updated_at_ms: 100,
        transport: McpTransportConfig::Http {
            url: "https://mcp.linear.app".to_string(),
            headers: vec![McpKeyValueEntry {
                name: "Authorization".to_string(),
                value: "Bearer super-secret-token".to_string(),
            }],
            launch: Some(McpManagedLaunch {
                command: "uvx".to_string(),
                args: vec!["ida-mcp".to_string(), "http".to_string()],
                env: vec![McpKeyValueEntry {
                    name: "IDA_TOKEN".to_string(),
                    value: "launch-secret-value".to_string(),
                }],
            }),
        },
    };

    {
        let (db, ()) = Database::open_and_hydrate(&db_path, |db| {
            db.upsert_workspace(&ws, None)?;
            db.upsert_mcp_server(&http_server, &cipher)?;

            // Roundtrip decrypts transparently.
            let loaded = db.read().list_mcp_servers(&cipher)?;

            assert_eq!(loaded, vec![http_server.clone()]);

            // Duplicate global name violates unique index.
            let dup_global = McpServerConfig {
                id: McpServerId::from("mcp-http-dup"),
                ..http_server.clone()
            };

            let dup_err = db
                .upsert_mcp_server(&dup_global, &cipher)
                .expect_err("duplicate global name must fail");

            assert!(dup_err.is_constraint_violation());

            // Invalid scope/workspace_id combination violates CHECK constraint.
            let bad_scope = McpServerConfig {
                id: McpServerId::from("mcp-bad"),
                name: "Bad".to_string(),
                scope: McpServerScope::Workspace,
                workspace_id: None,
                enabled: true,
                updated_at_ms: 101,
                transport: McpTransportConfig::Stdio {
                    command: "node".to_string(),
                    args: vec![],
                    env: vec![],
                    share_via_http: false,
                },
            };

            let bad_err = db
                .upsert_mcp_server(&bad_scope, &cipher)
                .expect_err("invalid scope must fail");

            assert!(bad_err.is_constraint_violation());

            Ok(())
        })
        .unwrap();

        drop(db);
    }

    // Verify raw config_json in SQLite does NOT contain plaintext secret.
    {
        let raw = Connection::open(&db_path).unwrap();

        let raw_config: String = raw
            .query_row(
                "SELECT config_json FROM mcp_servers WHERE id = 'mcp-http'",
                [],
                |row| row.get(0),
            )
            .unwrap();

        assert!(!raw_config.contains("super-secret-token"));
        assert!(!raw_config.contains("launch-secret-value"));
        assert!(raw_config.contains("Authorization"));
        assert!(raw_config.contains("IDA_TOKEN"));
    }

    // Deleting server cascades mcp_secrets.
    {
        let (db, deleted) =
            Database::open_and_hydrate(&db_path, |db| db.delete_mcp_server(&http_server.id))
                .unwrap();

        assert!(deleted);

        drop(db);
    }

    let raw = Connection::open(&db_path).unwrap();

    let remaining_secrets: i64 = raw
        .query_row("SELECT COUNT(*) FROM mcp_secrets", [], |row| row.get(0))
        .unwrap();

    assert_eq!(remaining_secrets, 0);
}

#[test]
fn transcript_media_refs_sparse_cursor_pagination_and_rewind_truncation() {
    let _ = Database::open_in_memory_and_hydrate(|db| {
        let ws = make_workspace("ws-tr", "/repo/tr", None);

        db.upsert_workspace(&ws, None).unwrap();

        let chat = make_chat("chat-tr", "ws-tr", None);

        db.upsert_chat(&chat).unwrap();

        let blob_a = BlobId::from("a".repeat(64));
        let blob_b = BlobId::from("b".repeat(64));
        let blob_draft = BlobId::from("c".repeat(64));
        let render_id = HtmlRenderId::from("d".repeat(64));

        let items = [
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u1"),
                turn: 1,
                text: "First".to_string(),
                attachments: vec![BlobRef {
                    blob_id: blob_a.clone(),
                    media_type: "image/png".to_string(),
                    byte_length: 128,
                }],
                references: None,
                created_at_ms: 10,
            })),
            TranscriptItem::ToolCall(Box::new(ToolCallItem {
                id: TranscriptItemId::from("t1"),
                turn: 1,
                tool_call_id: ToolCallId::from("tc-1"),
                name: "html_render".to_string(),
                title: "Chart".to_string(),
                tool_type: ToolCallType::Other,
                status: ToolCallStatus::Completed,
                locations: vec![],
                diffs: None,
                images: None,
                html_render: Some(HtmlRenderRef {
                    render_id: render_id.clone(),
                    title: "Chart".to_string(),
                    height: 300,
                    byte_length: 400,
                }),
                input_text: None,
                output_text: None,
                exit_code: Some(0),
                created_at_ms: 15,
            })),
            TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                id: TranscriptItemId::from("a1"),
                turn: 1,
                text: "Reply 1".to_string(),
                images: None,
                async_questions: None,
                streaming: true,
                created_at_ms: 20,
            })),
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u2"),
                turn: 2,
                text: "Second".to_string(),
                attachments: vec![BlobRef {
                    blob_id: blob_b.clone(),
                    media_type: "image/png".to_string(),
                    byte_length: 256,
                }],
                references: None,
                created_at_ms: 30,
            })),
        ];

        // Insert with sparse seqs (0, 2, 5, 10) to verify cursor pagination handles gaps cleanly.
        db.upsert_transcript_item(&chat.chat_id, 0, &items[0])
            .unwrap();

        db.upsert_transcript_item(&chat.chat_id, 2, &items[1])
            .unwrap();

        db.upsert_transcript_item(&chat.chat_id, 5, &items[2])
            .unwrap();

        db.upsert_transcript_item(&chat.chat_id, 10, &items[3])
            .unwrap();

        // Save draft with attachment + file ref; draft blob must appear in GC references.
        let draft = StoredComposerDraft {
            text: "unsent".to_string(),
            attachments: vec![BlobRef {
                blob_id: blob_draft.clone(),
                media_type: "image/webp".to_string(),
                byte_length: 64,
            }],
            references: vec![FileReference {
                relative_path: "src/lib.rs".to_string(),
                absolute_path: "/repo/tr/src/lib.rs".to_string(),
                reference_type: FileReferenceType::File,
            }],
        };

        db.set_draft(&chat.chat_id, &draft, 50).unwrap();

        assert_eq!(db.read().get_draft(&chat.chat_id).unwrap(), Some(draft));

        let blobs = db.read().list_referenced_blob_ids().unwrap();
        let renders = db.read().list_referenced_html_render_ids().unwrap();

        assert_eq!(
            blobs,
            HashSet::from([blob_a.clone(), blob_b.clone(), blob_draft.clone()])
        );
        assert_eq!(renders, HashSet::from([render_id.clone()]));

        // Cursor pagination over sparse seqs (0, 2, 5, 10).
        let tail = db.read().get_transcript_tail(&chat.chat_id, 2).unwrap();

        assert_eq!(tail.items.len(), 2);
        assert_eq!(tail.first_seq, Some(5));
        assert_eq!(tail.last_seq, Some(10));
        assert!(tail.has_more_before);
        assert_eq!(tail.total_items, 4);

        let prev = db
            .read()
            .get_transcript_page_before(&chat.chat_id, tail.first_seq.unwrap(), 2)
            .unwrap();

        assert_eq!(prev.items.len(), 2);
        assert_eq!(prev.first_seq, Some(0));
        assert_eq!(prev.last_seq, Some(2));
        assert!(!prev.has_more_before);

        // Truncate from seq 5 drops a1 & u2 AND drops blob_b from media_refs while keeping blob_a + render + draft.
        let truncated = db.truncate_transcript_from_seq(&chat.chat_id, 5).unwrap();

        assert_eq!(truncated, 2);

        let blobs_after = db.read().list_referenced_blob_ids().unwrap();

        assert_eq!(blobs_after, HashSet::from([blob_a, blob_draft]));

        Ok(())
    })
    .unwrap();
}

#[test]
fn app_state_salvages_valid_fields_when_one_field_is_corrupted() {
    let _ = Database::open_in_memory_and_hydrate(|db| {
        let mut prefs = create_default_preferences();

        prefs.theme = ThemePreference::Light;
        prefs.font_size = 18.0;
        prefs.locale = LocalePreference::ZhCn;

        db.set_preferences(&prefs, 100).unwrap();

        // Corrupt a single field (`fontSize`) directly in SQLite.
        let mut raw = db.read().get_app_state_raw("preferences").unwrap().unwrap();

        raw.as_object_mut()
            .unwrap()
            .insert("fontSize".to_string(), json!("not-a-number"));

        db.set_app_state_raw("preferences", &raw, 101).unwrap();

        let recovered = db.read().get_preferences().unwrap();

        // Corrupted field falls back to default, while all other user settings survive intact.
        assert_eq!(recovered.font_size, create_default_preferences().font_size);
        assert_eq!(recovered.theme, ThemePreference::Light);
        assert_eq!(recovered.locale, LocalePreference::ZhCn);

        Ok(())
    })
    .unwrap();
}

#[test]
fn chat_backend_meta_fork_subagent_rebind_and_tombstones() {
    let _ = Database::open_in_memory_and_hydrate(|db| {
        let provider = ProviderConfig {
            id: ProviderId::from("codex"),
            name: "Codex".to_string(),
            icon: "codex".to_string(),
            accent_color: None,
            enabled: true,
            is_builtin: true,
            options: ProviderOptions::Codex(CodexProviderOptions {
                binary_path: String::new(),
                home_path: String::new(),
                allow_bypass_permissions: true,
                extra_args: vec![],
                debug_log: false,
                custom_api: None,
            }),
            env: vec![],
            models: None,
            prompt_cache_ttl: None,
            sort_order: 2,
        };

        db.upsert_provider(&provider, 10).unwrap();

        let ws = make_workspace("ws-fork", "/repo/fork", Some("codex"));

        db.upsert_workspace(&ws, None).unwrap();

        let mut source = make_chat("chat-src", "ws-fork", Some("codex"));

        source.provider_type = ProviderType::Codex;

        source.backend_meta.turn_checkpoints.insert(
            1,
            TurnCheckpointRecord {
                user_message_id: Some("u1".to_string()),
                assistant_message_id: Some("a1".to_string()),
                remote_turn_id: Some("rt-1".to_string()),
            },
        );

        source.backend_meta.last_turn_metrics = Some(ChatTurnMetrics {
            turn: 1,
            ttft_ms: Some(420),
            api_ttft_ms: Some(380),
            cache_hit_rate: Some(0.75),
            cached_read_tokens: Some(750),
            cache_write_tokens: Some(50),
            total_input_tokens: Some(1000),
            output_tokens: Some(100),
            generation_ms: Some(1800),
            tokens_per_sec: Some(55.5),
            tokens_per_sec_estimated: false,
            streaming: false,
            updated_at_ms: 200,
        });

        db.upsert_chat(&source).unwrap();

        let reloaded = db.read().get_chat(&source.chat_id).unwrap().unwrap();

        assert_eq!(reloaded.backend_meta, source.backend_meta);

        // Seed transcript with subagent + background task and test fork + rebind.
        let sub_id = SubagentId::from("sub-old");
        let new_sub_id = SubagentId::from("sub-new");
        let bg_id = BackgroundTaskId::from("bg-1");
        let sub_blob = BlobId::from("e".repeat(64));

        let sub_summary = SubagentSummary {
            subagent_id: sub_id.clone(),
            parent_subagent_id: None,
            turn: 1,
            label: "Explorer".to_string(),
            agent_type: Some("research".to_string()),
            model: None,
            effort: None,
            status: SubagentStatus::Completed,
            started_at_ms: 100,
            settled_at_ms: Some(150),
            tokens: Some(500),
            tool_count: Some(3),
            current_operation: None,
            last_message: Some("Done".to_string()),
            error: None,
            is_background: false,
            can_stop: false,
            has_transcript: true,
        };

        db.upsert_chat_subagent(&source.chat_id, &sub_summary, Some(150))
            .unwrap();

        db.upsert_subagent_item(
            &source.chat_id,
            &sub_id,
            0,
            &TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("sub-u1"),
                turn: 1,
                text: "Inspect".to_string(),
                attachments: vec![BlobRef {
                    blob_id: sub_blob.clone(),
                    media_type: "image/png".to_string(),
                    byte_length: 99,
                }],
                references: None,
                created_at_ms: 110,
            })),
        )
        .unwrap();

        db.rebind_subagent_id(&source.chat_id, &sub_id, &new_sub_id)
            .unwrap();

        assert_eq!(
            db.read()
                .get_subagent_tail(&source.chat_id, &new_sub_id, 10)
                .unwrap()
                .items
                .len(),
            1
        );
        assert!(
            db.read()
                .list_referenced_blob_ids()
                .unwrap()
                .contains(&sub_blob)
        );

        let bg_task = BackgroundTask {
            task_id: bg_id.clone(),
            group_id: "bg-g1".to_string(),
            turn: 1,
            task_type: BackgroundTaskType::Command,
            label: "cargo test".to_string(),
            command: Some("cargo test".to_string()),
            cwd: Some("/repo/fork".to_string()),
            status: BackgroundTaskStatus::Completed,
            started_at_ms: 120,
            settled_at_ms: Some(180),
            duration_ms: Some(60),
            exit_code: Some(0),
            progress: None,
            summary: Some("passed".to_string()),
            error: None,
            output_preview: None,
            output_file: None,
            resource_links: None,
            parent_tool_call_id: None,
            parent_subagent_id: None,
            can_stop: Some(false),
            has_output: Some(false),
            is_daemon: None,
        };

        db.upsert_chat_background_task(&source.chat_id, &bg_task, Some(180))
            .unwrap();

        db.replace_transcript(
            &source.chat_id,
            &[
                TranscriptItem::Subagent(Box::new(SubagentItem {
                    id: TranscriptItemId::from("item-sub"),
                    summary: SubagentSummary {
                        subagent_id: new_sub_id.clone(),
                        parent_subagent_id: None,
                        turn: 1,
                        label: "Explorer".to_string(),
                        agent_type: Some("research".to_string()),
                        model: None,
                        effort: None,
                        status: SubagentStatus::Completed,
                        started_at_ms: 100,
                        settled_at_ms: Some(150),
                        tokens: Some(500),
                        tool_count: Some(3),
                        current_operation: None,
                        last_message: Some("Done".to_string()),
                        error: None,
                        is_background: false,
                        can_stop: false,
                        has_transcript: true,
                    },
                    created_at_ms: 100,
                })),
                TranscriptItem::BackgroundTask(Box::new(BackgroundTaskItem {
                    id: TranscriptItemId::from("item-bg"),
                    turn: 1,
                    task_id: bg_id,
                    group_id: "bg-g1".to_string(),
                    task_type: BackgroundTaskType::Command,
                    label: "cargo test".to_string(),
                    command: Some("cargo test".to_string()),
                    cwd: Some("/repo/fork".to_string()),
                    status: BackgroundTaskStatus::Completed,
                    started_at_ms: 120,
                    settled_at_ms: Some(180),
                    duration_ms: Some(60),
                    exit_code: Some(0),
                    progress: None,
                    summary: Some("passed".to_string()),
                    error: None,
                    output_preview: None,
                    output_file: None,
                    resource_links: None,
                    parent_tool_call_id: None,
                    parent_subagent_id: None,
                    can_stop: Some(false),
                    has_output: Some(false),
                    created_at_ms: 120,
                })),
            ],
        )
        .unwrap();

        let mut forked = make_chat("chat-fork", "ws-fork", Some("codex"));

        forked.provider_type = ProviderType::Codex;
        forked.parent_chat_id = Some(source.chat_id.clone());

        forked.backend_meta.pending_native_fork = Some(PendingNativeFork {
            source_chat_id: source.chat_id.as_str().to_string(),
            source_external_chat_id: source.external_chat_id.as_str().to_string(),
            source_provider_id: "codex".to_string(),
            source_provider_type: ProviderType::Codex,
            source_total_items: 2,
            source_last_item_id: Some("item-bg".to_string()),
        });

        let copied = db.fork_chat_record(&forked, &source.chat_id, 1).unwrap();

        assert_eq!(copied, 2);
        assert_eq!(
            db.read()
                .list_chat_subagents(&forked.chat_id)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            db.read()
                .list_chat_background_tasks(&forked.chat_id)
                .unwrap()
                .len(),
            1
        );

        // Deleting source sets forked.parent_chat_id to NULL and records tombstone.
        assert!(
            db.delete_chat(&source.chat_id, &ChatDeleteOptions::default())
                .unwrap()
        );
        assert!(
            db.read()
                .is_chat_deleted(ProviderType::Codex, &source.external_chat_id)
                .unwrap()
        );
        assert_eq!(
            db.read()
                .get_chat(&forked.chat_id)
                .unwrap()
                .unwrap()
                .parent_chat_id,
            None
        );
        // Forked chat still keeps subagent blob alive in media_refs!
        assert!(
            db.read()
                .list_referenced_blob_ids()
                .unwrap()
                .contains(&sub_blob)
        );

        // Patch chat title via dynamic update_chat.
        let updated = db
            .update_chat(
                &forked.chat_id,
                &ChatRecordPatch {
                    title: Some("Renamed Fork".to_string()),
                    ..ChatRecordPatch::default()
                },
            )
            .unwrap()
            .unwrap();

        assert_eq!(updated.title, "Renamed Fork");
        assert_eq!(
            db.read()
                .list_chats(&ChatListFilter {
                    workspace_id: Some(ws.id.clone()),
                    ..ChatListFilter::default()
                })
                .unwrap()
                .len(),
            1
        );

        Ok(())
    })
    .unwrap();
}

#[test]
fn repo_trust_external_cache_and_remote_tables_roundtrip() {
    let _ = Database::open_in_memory_and_hydrate(|db| {
        let ws = make_workspace("ws-misc", "/repo/misc", None);

        db.upsert_workspace(&ws, None).unwrap();

        let trust = RepoScriptTrustRecord {
            workspace_id: ws.id.clone(),
            target_key: "workspace_pretrust".to_string(),
            latest_hash: Some("hash-1".to_string()),
            previous_hashes: vec!["hash-0".to_string()],
            always_trust: false,
            approved_files: vec![RepoScriptFileDigest {
                display_path: ".claude/settings.json".to_string(),
                sha256: "f".repeat(64),
            }],
            approved_at_ms: 100,
            updated_at_ms: 200,
        };

        db.upsert_repo_script_trust(&trust).unwrap();

        assert_eq!(
            db.read()
                .get_repo_script_trust(&ws.id, "workspace_pretrust")
                .unwrap(),
            Some(trust)
        );

        let cache = ExternalChatCacheRecord {
            file_path: "/home/dev/.claude/projects/chat.jsonl".to_string(),
            source: ExternalChatSource::Claude,
            provider_type: ProviderType::Claude,
            external_chat_id: ExternalChatId::from("ext-claude-1"),
            mtime_ms: 1000,
            size_bytes: 2048,
            cwd: Some("/repo/misc".to_string()),
            title: "Imported".to_string(),
            preview_snippet: Some("Hello".to_string()),
            message_count: 5,
            created_at_ms: 500,
            updated_at_ms: 900,
            skipped: false,
            cached_at_ms: 1000,
        };

        db.upsert_external_chat_cache(slice::from_ref(&cache))
            .unwrap();

        assert_eq!(
            db.read()
                .find_external_chat_cache_by_external_id(
                    ProviderType::Claude,
                    &cache.external_chat_id
                )
                .unwrap(),
            Some(cache)
        );

        let host = StoredRemoteHostConfig {
            enabled: true,
            device_name: "Devbox".to_string(),
            lan_enabled: true,
            lan_port: 47470,
            lan_announce: true,
            lan_wss_urls: vec!["wss://devbox.example.ts.net/v3".to_string()],
            web_app_url: Some("https://nmd.f32.io".to_string()),
            relay_url: Some("https://relay-vps.example.com".to_string()),
            relay_fallback_url: Some("https://relay.example.com".to_string()),
            relay_access_key_enc: Some(vec![1, 2, 3]),
            relay_host_token_enc: None,
            device_private_key_enc: vec![4, 5, 6],
            device_public_key_b64: "pub-host".to_string(),
            wt_cert_current: Some(StoredWebTransportCert {
                cert_der: vec![0x30, 0x82],
                key_der_enc: vec![7, 8, 9],
                expires_at_ms: 999_999,
            }),
            wt_cert_next: None,
            updated_at_ms: 100,
        };

        db.upsert_remote_host_config(&host).unwrap();

        assert_eq!(db.read().get_remote_host_config().unwrap(), Some(host));

        let web_device = StoredRemotePairedDevice {
            device_id: DeviceId::from("fedcba9876543210"),
            public_key_b64: "pub-web".to_string(),
            name: "Chrome on macOS".to_string(),
            platform: RemoteDevicePlatform::Web,
            app_version: "3.0.0-web".to_string(),
            paired_at_ms: 150,
            last_seen_at_ms: 150,
            last_hello_ms: 150,
            push_endpoint: None,
            push_token: None,
            push_environment: None,
            push_key_enc: None,
            push_types: Vec::new(),
        };

        db.upsert_remote_paired_device(&web_device).unwrap();

        assert_eq!(
            db.read()
                .get_remote_paired_device(&web_device.device_id)
                .unwrap()
                .unwrap()
                .platform,
            RemoteDevicePlatform::Web
        );

        let device = StoredRemotePairedDevice {
            device_id: DeviceId::from("0123456789abcdef"),
            public_key_b64: "pub-client".to_string(),
            name: "iPhone".to_string(),
            platform: RemoteDevicePlatform::Ios,
            app_version: "1.0.0".to_string(),
            paired_at_ms: 100,
            last_seen_at_ms: 100,
            last_hello_ms: 100,
            push_endpoint: None,
            push_token: None,
            push_environment: Some(RemotePushEnvironment::Production),
            push_key_enc: None,
            push_types: vec![RemotePushType::TurnFinished],
        };

        db.upsert_remote_paired_device(&device).unwrap();

        assert!(
            db.update_remote_paired_device_handshake(&RemoteDeviceHandshakeUpdate {
                device_id: device.device_id.clone(),
                name: "iPhone Pro".to_string(),
                platform: RemoteDevicePlatform::Ios,
                app_version: "1.1.0".to_string(),
                last_seen_at_ms: 200,
                last_hello_ms: 200,
            })
            .unwrap()
        );
        // Replayed or stale hello_ms must be rejected atomically without regressing last_hello_ms.
        assert!(
            !db.update_remote_paired_device_handshake(&RemoteDeviceHandshakeUpdate {
                device_id: device.device_id.clone(),
                name: "Replay".to_string(),
                platform: RemoteDevicePlatform::Ios,
                app_version: "1.1.0".to_string(),
                last_seen_at_ms: 201,
                last_hello_ms: 200,
            })
            .unwrap()
        );
        assert!(
            !db.update_remote_paired_device_handshake(&RemoteDeviceHandshakeUpdate {
                device_id: device.device_id.clone(),
                name: "Stale".to_string(),
                platform: RemoteDevicePlatform::Ios,
                app_version: "1.1.0".to_string(),
                last_seen_at_ms: 202,
                last_hello_ms: 150,
            })
            .unwrap()
        );
        assert!(
            db.update_remote_paired_device_push(&RemoteDevicePushUpdate {
                device_id: device.device_id.clone(),
                push_endpoint: Some("https://push.example.com".to_string()),
                push_token: Some("tok".to_string()),
                push_environment: Some(RemotePushEnvironment::Sandbox),
                push_key_enc: Some(vec![9, 8, 7]),
                push_types: vec![
                    RemotePushType::ApprovalNeeded,
                    RemotePushType::ArtifactReviewNeeded,
                ],
            })
            .unwrap()
        );
        assert_eq!(
            db.read()
                .find_remote_paired_device_by_public_key("pub-client")
                .unwrap()
                .unwrap()
                .name,
            "iPhone Pro"
        );

        Ok(())
    })
    .unwrap();
}

#[test]
fn terminals_crud_promote_rebind_and_foreign_key_cascades() {
    let _ = Database::open_in_memory_and_hydrate(|db| {
        let workspace = make_workspace("ws-term", "/repo/term", None);
        let chat_a = make_chat("chat-a", "ws-term", None);
        let chat_b = make_chat("chat-b", "ws-term", None);

        db.upsert_workspace(&workspace, None).unwrap();
        db.upsert_chat(&chat_a).unwrap();
        db.upsert_chat(&chat_b).unwrap();

        let tab = TerminalRecord {
            id: TerminalId::from("term-tab-1"),
            workspace_id: workspace.id.clone(),
            placement: TerminalPlacement::WorkspaceTab,
            profile_id: Some(TerminalProfileId::from("detected:pwsh")),
            cwd: "/repo/term".to_string(),
            shell: "pwsh".to_string(),
            title: "PowerShell 7".to_string(),
            custom_title: None,
            hibernated: false,
            created_at_ms: 100,
            updated_at_ms: 100,
        };

        let drawer = TerminalRecord {
            id: TerminalId::from("term-drawer-1"),
            workspace_id: workspace.id.clone(),
            placement: TerminalPlacement::ChatDrawer {
                chat_id: chat_a.chat_id.clone(),
                open: true,
            },
            profile_id: None,
            cwd: "/repo/term".to_string(),
            shell: "zsh".to_string(),
            title: "zsh".to_string(),
            custom_title: Some("  Dev Server  ".to_string()),
            hibernated: false,
            created_at_ms: 110,
            updated_at_ms: 110,
        };

        db.upsert_terminal(&tab).unwrap();
        db.upsert_terminal(&drawer).unwrap();

        assert_eq!(db.read().list_terminals().unwrap().len(), 2);
        assert_eq!(
            db.read()
                .list_workspace_terminals(&workspace.id)
                .unwrap()
                .len(),
            2
        );

        let loaded_drawer = db.read().get_chat_drawer(&chat_a.chat_id).unwrap().unwrap();

        assert_eq!(loaded_drawer.id, drawer.id);
        assert_eq!(loaded_drawer.custom_title.as_deref(), Some("Dev Server"));
        assert!(loaded_drawer.placement.is_drawer_open());

        // Unique index prevents attaching a second drawer to the same chat.
        let duplicate_drawer = TerminalRecord {
            id: TerminalId::from("term-drawer-dup"),
            ..drawer.clone()
        };

        assert!(db.upsert_terminal(&duplicate_drawer).is_err());

        // Meta, rename, hibernation, and drawer-open updates.
        assert!(
            db.update_terminal_meta(&tab.id, "cargo test", "/repo/term/sub", "pwsh", 200)
                .unwrap()
        );
        assert!(
            db.rename_terminal(&tab.id, Some("Build Shell"), 210)
                .unwrap()
        );
        assert!(db.set_terminal_hibernated(&tab.id, true, 220).unwrap());
        assert!(!db.set_terminal_drawer_open(&tab.id, true, 230).unwrap());
        assert!(db.set_terminal_drawer_open(&drawer.id, false, 240).unwrap());

        let updated_tab = db.read().get_terminal(&tab.id).unwrap().unwrap();

        assert_eq!(updated_tab.title, "cargo test");
        assert_eq!(updated_tab.cwd, "/repo/term/sub");
        assert_eq!(updated_tab.custom_title.as_deref(), Some("Build Shell"));
        assert!(updated_tab.hibernated);

        // Rebinding chat drawer migrates ownership seamlessly (e.g. /new or /clear).
        assert!(
            db.rebind_chat_drawer(&chat_a.chat_id, &chat_b.chat_id, 250)
                .unwrap()
        );
        assert!(
            db.read()
                .get_chat_drawer(&chat_a.chat_id)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            db.read()
                .get_chat_drawer(&chat_b.chat_id)
                .unwrap()
                .unwrap()
                .id,
            drawer.id
        );

        // Deleting chat_b cascades its attached drawer while keeping standalone tabs intact.
        db.delete_chat(&chat_b.chat_id, &ChatDeleteOptions::default())
            .unwrap();

        assert!(db.read().get_terminal(&drawer.id).unwrap().is_none());
        assert!(db.read().get_terminal(&tab.id).unwrap().is_some());

        // Promoting a drawer clears chat_id and drawer_open without losing the record.
        let drawer_2 = TerminalRecord {
            id: TerminalId::from("term-drawer-2"),
            placement: TerminalPlacement::ChatDrawer {
                chat_id: chat_a.chat_id.clone(),
                open: true,
            },
            ..drawer
        };

        db.upsert_terminal(&drawer_2).unwrap();

        assert!(db.promote_drawer_to_tab(&drawer_2.id, 300).unwrap());

        let promoted = db.read().get_terminal(&drawer_2.id).unwrap().unwrap();

        assert_eq!(promoted.placement, TerminalPlacement::WorkspaceTab);
        assert_eq!(promoted.created_at_ms, 300);

        // Deleting the workspace cascades all remaining workspace terminals.
        db.delete_workspace(&workspace.id).unwrap();

        assert!(db.read().list_terminals().unwrap().is_empty());

        Ok(())
    })
    .unwrap();
}

#[test]
fn upgrades_v2_database_to_v3_with_terminals_table() {
    let dir = tempdir().expect("temp dir");
    let db_path = dir.path().join("upgrade-v2-v3.db");

    {
        let db = Database::open(&db_path).unwrap();

        drop(db);

        let raw = Connection::open(&db_path).unwrap();

        raw.execute_batch("DROP TABLE terminals; PRAGMA user_version = 2;")
            .unwrap();
    }

    let (_upgraded, (version, terminals)) = Database::open_and_hydrate(&db_path, |db| {
        Ok((db.read().schema_version()?, db.read().list_terminals()?))
    })
    .unwrap();

    assert_eq!(version, CURRENT_SCHEMA_VERSION);
    assert!(terminals.is_empty());
}

#[test]
fn orthogonal_chat_titles_and_v3_to_v4_migration() {
    let dir = tempdir().expect("temp dir");
    let db_path = dir.path().join("chat-titles-v4.db");

    {
        let (db, ()) = Database::open_and_hydrate(&db_path, |db| {
            db.upsert_workspace(&make_workspace("ws-title", "/repo", None), None)?;

            let mut untitled = make_chat("chat-untitled", "ws-title", None);

            untitled.title = "New Chat".to_string();

            db.upsert_chat(&untitled)?;

            let mut named = make_chat("chat-named", "ws-title", None);

            named.title = "Existing Auto Title".to_string();

            db.upsert_chat(&named)?;

            Ok(())
        })
        .unwrap();

        drop(db);

        // Simulate a v3 database without custom_title and with the legacy "New Chat" sentinel.
        let raw = Connection::open(&db_path).unwrap();

        raw.execute_batch("ALTER TABLE chats DROP COLUMN custom_title; PRAGMA user_version = 3;")
            .unwrap();
    }

    let _ = Database::open_and_hydrate(&db_path, |db| {
        assert_eq!(db.read().schema_version().unwrap(), CURRENT_SCHEMA_VERSION);

        let migrated_untitled = db
            .read()
            .get_chat(&ChatId::from("chat-untitled"))
            .unwrap()
            .expect("untitled chat exists");

        assert_eq!(migrated_untitled.title, "");
        assert_eq!(migrated_untitled.custom_title, None);
        assert_eq!(migrated_untitled.effective_title(), "");

        let migrated_named = db
            .read()
            .get_chat(&ChatId::from("chat-named"))
            .unwrap()
            .expect("named chat exists");

        assert_eq!(migrated_named.title, "Existing Auto Title");
        assert_eq!(migrated_named.custom_title, None);
        assert_eq!(migrated_named.effective_title(), "Existing Auto Title");

        // Auto title update sets title without creating a custom_title override.
        let auto_1 = db
            .update_chat_auto_title(&ChatId::from("chat-untitled"), "First Harness Title", 1000)
            .unwrap()
            .expect("updated chat");

        assert_eq!(auto_1.title, "First Harness Title");
        assert_eq!(auto_1.custom_title, None);
        assert_eq!(auto_1.effective_title(), "First Harness Title");

        // User rename writes custom_title while preserving the harness title column orthogonally.
        let pinned = db
            .rename_chat(&ChatId::from("chat-untitled"), Some("Pinned Tab"), 2000)
            .unwrap()
            .expect("renamed chat");

        assert_eq!(pinned.title, "First Harness Title");
        assert_eq!(pinned.custom_title.as_deref(), Some("Pinned Tab"));
        assert_eq!(pinned.effective_title(), "Pinned Tab");

        // Subsequent harness auto title updates title without overwriting custom_title or
        // regressing updated_at_ms when an upstream event provides an older timestamp.
        let auto_2 = db
            .update_chat_auto_title(&ChatId::from("chat-untitled"), "Later Harness Title", 1500)
            .unwrap()
            .expect("auto updated while locked");

        assert_eq!(auto_2.title, "Later Harness Title");
        assert_eq!(auto_2.custom_title.as_deref(), Some("Pinned Tab"));
        assert_eq!(auto_2.effective_title(), "Pinned Tab");
        assert_eq!(auto_2.updated_at_ms, 2000);

        // Clearing custom_title restores the latest harness auto title immediately.
        let unlocked = db
            .rename_chat(&ChatId::from("chat-untitled"), None, 4000)
            .unwrap()
            .expect("unlocked chat");

        assert_eq!(unlocked.title, "Later Harness Title");
        assert_eq!(unlocked.custom_title, None);
        assert_eq!(unlocked.effective_title(), "Later Harness Title");

        Ok(())
    })
    .unwrap();
}

#[test]
fn upgrades_v1_through_v8_preserving_subagent_children_and_fk_integrity() {
    let dir = tempdir().expect("temp dir");
    let db_path = dir.path().join("upgrade-v1-v8.db");

    {
        let (db, ()) = Database::open_and_hydrate(&db_path, |db| {
            db.upsert_workspace(&make_workspace("ws-v1", "/repo/v1", None), None)?;
            db.upsert_chat(&make_chat("chat-v1", "ws-v1", None))?;

            db.upsert_remote_paired_device(&StoredRemotePairedDevice {
                device_id: DeviceId::from("dev-v1"),
                public_key_b64: "pub-v1".to_string(),
                name: "iPad".to_string(),
                platform: RemoteDevicePlatform::Ipados,
                app_version: "1.0.0".to_string(),
                paired_at_ms: 100,
                last_seen_at_ms: 100,
                last_hello_ms: 100,
                push_endpoint: None,
                push_token: None,
                push_environment: None,
                push_key_enc: None,
                push_types: Vec::new(),
            })?;

            Ok(())
        })
        .unwrap();

        drop(db);

        // Downgrade the schema to v1 with a subagent row + child transcript row so the v1->v2
        // table rebuild and v5->v6 remote table rebuild must execute cleanly with FK checks.
        let raw = Connection::open(&db_path).unwrap();

        raw.execute_batch(
            "PRAGMA foreign_keys = OFF;
             DROP TABLE transcript_search_fts;
             DROP TABLE transcript_search_docs;
             DROP TABLE terminals;
             DROP TABLE chat_subagents;
             CREATE TABLE chat_subagents (
               chat_id            TEXT NOT NULL REFERENCES chats(chat_id) ON DELETE CASCADE,
               subagent_id        TEXT NOT NULL,
               group_id           TEXT NOT NULL DEFAULT '',
               parent_subagent_id TEXT,
               turn               INTEGER NOT NULL DEFAULT 0,
               label              TEXT NOT NULL,
               agent_type         TEXT,
               model              TEXT,
               effort             TEXT,
               status             TEXT NOT NULL,
               tokens             INTEGER,
               started_at_ms      INTEGER NOT NULL,
               settled_at_ms      INTEGER,
               last_message       TEXT,
               can_stop           INTEGER NOT NULL DEFAULT 0,
               has_transcript     INTEGER NOT NULL DEFAULT 1,
               updated_at_ms      INTEGER NOT NULL,
               PRIMARY KEY (chat_id, subagent_id)
             );
             INSERT INTO chat_subagents (
               chat_id, subagent_id, group_id, turn, label, status, started_at_ms, updated_at_ms
             ) VALUES ('chat-v1', 'sub-v1', 'grp-1', 1, 'Legacy Worker', 'completed', 100, 100);
             INSERT INTO subagent_transcript_items (
               chat_id, subagent_id, seq, item_id, turn, kind, payload_json, created_at_ms
             ) VALUES ('chat-v1', 'sub-v1', 0, 'sub-item-1', 1, 'user_message', '{}', 100);
             PRAGMA user_version = 1;
             PRAGMA foreign_keys = ON;",
        )
        .unwrap();
    }

    let (upgraded, (version, subagents, devices)) = Database::open_and_hydrate(&db_path, |db| {
        Ok((
            db.read().schema_version()?,
            db.read().list_chat_subagents(&ChatId::from("chat-v1"))?,
            db.read().list_remote_paired_devices()?,
        ))
    })
    .expect("v1 -> v8 migration must succeed");

    assert_eq!(version, CURRENT_SCHEMA_VERSION);
    assert_eq!(subagents.len(), 1);
    assert_eq!(subagents[0].summary.label, "Legacy Worker");
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].name, "iPad");

    drop(upgraded);

    let raw = Connection::open(&db_path).unwrap();

    let idx_count: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_remote_devices_last_seen'",
            [],
            |row| row.get(0),
        )
        .unwrap();

    assert_eq!(idx_count, 1);
}

#[test]
fn count_deleted_tombstones_contiguous_check_and_incremental_transcript_delta() {
    let _ = Database::open_in_memory_and_hydrate(|db| {
        assert_eq!(db.read().count_deleted_tombstones().unwrap(), 0);

        let ws = make_workspace("ws-delta", "/repo/delta", None);

        db.upsert_workspace(&ws, None).unwrap();

        let chat = make_chat("chat-delta", "ws-delta", None);

        db.upsert_chat(&chat).unwrap();

        // Tombstone count matches storage stats across inserts and clears.
        let tombstone_chat = make_chat("chat-tomb", "ws-delta", None);

        db.upsert_chat(&tombstone_chat).unwrap();

        db.delete_chat(&tombstone_chat.chat_id, &ChatDeleteOptions::default())
            .unwrap();

        assert_eq!(db.read().count_deleted_tombstones().unwrap(), 1);
        assert_eq!(
            db.read().count_deleted_tombstones().unwrap(),
            db.read()
                .get_storage_stats()
                .unwrap()
                .deleted_tombstone_count
        );

        // Empty chat matches contiguous len 0, not 1.
        assert!(
            db.read()
                .transcript_matches_contiguous_len(&chat.chat_id, 0)
                .unwrap()
        );
        assert!(
            !db.read()
                .transcript_matches_contiguous_len(&chat.chat_id, 1)
                .unwrap()
        );

        let blob_0 = BlobId::from("1".repeat(64));
        let blob_1 = BlobId::from("2".repeat(64));
        let blob_2 = BlobId::from("3".repeat(64));

        let item_0 = TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u0"),
            turn: 1,
            text: "first".to_string(),
            attachments: vec![BlobRef {
                blob_id: blob_0.clone(),
                media_type: "image/png".to_string(),
                byte_length: 10,
            }],
            references: None,
            created_at_ms: 10,
        }));

        let item_1 = TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from("a1"),
            turn: 1,
            text: "initial reply".to_string(),
            images: Some(vec![BlobRef {
                blob_id: blob_1.clone(),
                media_type: "image/png".to_string(),
                byte_length: 12,
            }]),
            async_questions: None,
            streaming: true,
            created_at_ms: 20,
        }));

        // Incremental append into an empty chat.
        db.apply_transcript_delta(&chat.chat_id, None, &[(0, item_0), (1, item_1)])
            .unwrap();

        assert!(
            db.read()
                .transcript_matches_contiguous_len(&chat.chat_id, 2)
                .unwrap()
        );
        assert!(
            !db.read()
                .transcript_matches_contiguous_len(&chat.chat_id, 3)
                .unwrap()
        );
        assert_eq!(
            db.read().list_referenced_blob_ids().unwrap(),
            HashSet::from([blob_0.clone(), blob_1])
        );

        // Update seq 1 in place (replacing its image ref with blob_2) and append seq 2 without
        // touching seq 0.
        let item_1_updated = TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from("a1"),
            turn: 1,
            text: "updated reply".to_string(),
            images: Some(vec![BlobRef {
                blob_id: blob_2.clone(),
                media_type: "image/png".to_string(),
                byte_length: 14,
            }]),
            async_questions: None,
            streaming: false,
            created_at_ms: 20,
        }));

        let item_2 = TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u2"),
            turn: 2,
            text: "second".to_string(),
            attachments: Vec::new(),
            references: None,
            created_at_ms: 30,
        }));

        db.apply_transcript_delta(&chat.chat_id, None, &[(1, item_1_updated), (2, item_2)])
            .unwrap();

        assert!(
            db.read()
                .transcript_matches_contiguous_len(&chat.chat_id, 3)
                .unwrap()
        );
        assert_eq!(
            db.read().list_referenced_blob_ids().unwrap(),
            HashSet::from([blob_0.clone(), blob_2])
        );

        // Combined truncate_from_seq=1 + upsert at seq=1 drops old seq 1 & 2 (and blob_2) atomically.
        let replacement_1 = TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u1-rewound"),
            turn: 2,
            text: "rewound prompt".to_string(),
            attachments: Vec::new(),
            references: None,
            created_at_ms: 40,
        }));

        db.apply_transcript_delta(&chat.chat_id, Some(1), &[(1, replacement_1)])
            .unwrap();

        let tail = db.read().get_transcript_tail(&chat.chat_id, 10).unwrap();

        assert_eq!(tail.total_items, 2);
        assert_eq!(tail.items[0].id().as_str(), "u0");
        assert_eq!(tail.items[1].id().as_str(), "u1-rewound");
        assert_eq!(
            db.read().list_referenced_blob_ids().unwrap(),
            HashSet::from([blob_0])
        );

        // Gap in seq numbers must fail the contiguous length check.
        let sparse_item = TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u5"),
            turn: 3,
            text: "sparse".to_string(),
            attachments: Vec::new(),
            references: None,
            created_at_ms: 50,
        }));

        db.upsert_transcript_item(&chat.chat_id, 5, &sparse_item)
            .unwrap();

        assert!(
            !db.read()
                .transcript_matches_contiguous_len(&chat.chat_id, 3)
                .unwrap()
        );

        Ok(())
    })
    .unwrap();
}

#[test]
fn temporary_workspaces_activate_and_purge_cascade() {
    let _ = Database::open_in_memory_and_hydrate(|db| {
        let mut perm_ws = make_workspace("ws-perm", "/repo/perm", None);
        let mut temp_keep = make_workspace("ws-temp-keep", "/repo/temp-keep", None);
        let mut temp_drop = make_workspace("ws-temp-drop", "/repo/temp-drop", None);

        perm_ws.temporary = false;
        temp_keep.temporary = true;
        temp_drop.temporary = true;

        db.upsert_workspace(&perm_ws, None).unwrap();
        db.upsert_workspace(&temp_keep, None).unwrap();
        db.upsert_workspace(&temp_drop, None).unwrap();

        let chat_perm = make_chat("chat-perm", "ws-perm", None);
        let chat_keep = make_chat("chat-keep", "ws-temp-keep", None);
        let chat_drop = make_chat("chat-drop", "ws-temp-drop", None);

        db.upsert_chat(&chat_perm).unwrap();
        db.upsert_chat(&chat_keep).unwrap();
        db.upsert_chat(&chat_drop).unwrap();

        let term_drop = TerminalRecord {
            id: TerminalId::from("term-drop"),
            workspace_id: WorkspaceId::from("ws-temp-drop"),
            placement: TerminalPlacement::WorkspaceTab,
            profile_id: None,
            cwd: "/repo/temp-drop".to_string(),
            shell: "pwsh".to_string(),
            title: "Temp Shell".to_string(),
            custom_title: None,
            hibernated: false,
            created_at_ms: 100,
            updated_at_ms: 100,
        };

        db.upsert_terminal(&term_drop).unwrap();

        // Promoting a temporary workspace persists it across temporary workspace purges.
        assert!(
            db.set_workspace_temporary(&WorkspaceId::from("ws-temp-keep"), false, 500)
                .unwrap()
        );

        let purge = db.delete_temporary_workspaces().unwrap();

        assert_eq!(purge.workspace_ids, vec![WorkspaceId::from("ws-temp-drop")]);
        assert_eq!(purge.chat_ids, vec![ChatId::from("chat-drop")]);
        assert_eq!(purge.terminal_ids, vec![TerminalId::from("term-drop")]);

        let remaining_ws: Vec<String> = db
            .read()
            .list_workspaces()
            .unwrap()
            .into_iter()
            .map(|ws| ws.id.to_string())
            .collect();

        assert_eq!(remaining_ws, vec!["ws-perm", "ws-temp-keep"]);
        assert!(
            !db.read()
                .get_workspace(&WorkspaceId::from("ws-temp-keep"))
                .unwrap()
                .unwrap()
                .temporary
        );
        assert!(
            db.read()
                .get_chat(&ChatId::from("chat-keep"))
                .unwrap()
                .is_some()
        );
        assert!(
            db.read()
                .get_chat(&ChatId::from("chat-drop"))
                .unwrap()
                .is_none()
        );
        assert!(db.read().list_terminals().unwrap().is_empty());

        Ok(())
    })
    .unwrap();
}

#[test]
fn pinned_workspaces_and_chats_persist_and_archive_clears_pin() {
    let _ = Database::open_in_memory_and_hydrate(|db| {
        let ws_a = make_workspace("ws-a", "/repo/a", None);
        let ws_b = make_workspace("ws-b", "/repo/b", None);
        let ws_c = make_workspace("ws-c", "/repo/c", None);

        db.upsert_workspace(&ws_a, Some(0)).unwrap();
        db.upsert_workspace(&ws_b, Some(1)).unwrap();
        db.upsert_workspace(&ws_c, Some(2)).unwrap();

        assert!(db.set_workspace_pinned(&ws_c.id, true, 300).unwrap());

        let listed_ws: Vec<(String, bool)> = db
            .read()
            .list_workspaces()
            .unwrap()
            .into_iter()
            .map(|ws| (ws.id.to_string(), ws.pinned))
            .collect();

        assert_eq!(
            listed_ws,
            vec![
                ("ws-c".to_string(), true),
                ("ws-a".to_string(), false),
                ("ws-b".to_string(), false),
            ]
        );

        let mut chat_1 = make_chat("chat-1", "ws-a", None);

        chat_1.tab_order = 0;

        let mut chat_2 = make_chat("chat-2", "ws-a", None);

        chat_2.tab_order = 1;

        db.upsert_chat(&chat_1).unwrap();
        db.upsert_chat(&chat_2).unwrap();

        assert!(
            db.set_chat_pinned(&chat_2.chat_id, true, 400)
                .unwrap()
                .expect("pinned chat")
                .pinned
        );

        let listed_chats: Vec<(String, bool)> = db
            .read()
            .list_chats(&ChatListFilter {
                workspace_id: Some(ws_a.id.clone()),
                ..ChatListFilter::default()
            })
            .unwrap()
            .into_iter()
            .map(|chat| (chat.chat_id.to_string(), chat.pinned))
            .collect();

        assert_eq!(
            listed_chats,
            vec![("chat-2".to_string(), true), ("chat-1".to_string(), false)]
        );

        // Archiving a pinned chat clears its pinned state.
        let archived = db
            .archive_chat(&chat_2.chat_id, 500)
            .unwrap()
            .expect("archived chat");

        assert_eq!(archived.lifecycle, ChatLifecycle::Archived);
        assert!(!archived.pinned);

        Ok(())
    })
    .unwrap();
}

#[test]
fn migrates_v9_to_v10_and_backfills_chat_last_activity_at_ms() {
    use nmd_protocol::chat::{
        ChatBackendMeta, ExternalImportMeta, TranscriptItem, UserMessageItem,
    };
    use nmd_protocol::workspace::ExternalChatSource;

    let dir = tempdir().expect("temp dir");
    let db_path = dir.path().join("migrate-v9-to-v10.sqlite3");

    {
        let (db, ()) = Database::open_and_hydrate(&db_path, |db| {
            let ws = make_workspace("ws-v10", "/repo-v10", None);

            db.upsert_workspace(&ws, None)?;

            let mut empty_chat = make_chat("chat-empty", "ws-v10", None);

            empty_chat.updated_at_ms = 5_000;
            empty_chat.last_activity_at_ms = None;

            db.upsert_chat(&empty_chat)?;

            let mut active_chat = make_chat("chat-active", "ws-v10", None);

            active_chat.updated_at_ms = 9_000;
            active_chat.last_activity_at_ms = None;

            db.upsert_chat(&active_chat)?;

            db.append_transcript_items(
                &active_chat.chat_id,
                0,
                &[TranscriptItem::UserMessage(Box::new(UserMessageItem {
                    id: TranscriptItemId::from("u-v10-1"),
                    turn: 1,
                    text: "Persisted message".to_string(),
                    attachments: Vec::new(),
                    references: None,
                    created_at_ms: 7_500,
                }))],
            )?;

            let mut external_chat = make_chat("chat-external", "ws-v10", None);

            external_chat.updated_at_ms = 8_200;
            external_chat.last_activity_at_ms = None;

            external_chat.backend_meta = ChatBackendMeta {
                external_import: Some(ExternalImportMeta {
                    source: ExternalChatSource::Claude,
                    imported_at_ms: 8_200,
                    source_cwd: None,
                    file_path: None,
                    synced_mtime_ms: None,
                    synced_size_bytes: None,
                    dismissed_mtime_ms: None,
                    dismissed_size_bytes: None,
                    last_local_write_at_ms: None,
                }),
                ..ChatBackendMeta::default()
            };

            db.upsert_chat(&external_chat)?;

            Ok(())
        })
        .unwrap();

        drop(db);

        // Simulate a v9 database without chats.last_activity_at_ms.
        let raw = Connection::open(&db_path).unwrap();

        raw.execute_batch(
            "ALTER TABLE chats DROP COLUMN last_activity_at_ms; PRAGMA user_version = 9;",
        )
        .unwrap();
    }

    let _ = Database::open_and_hydrate(&db_path, |db| {
        assert_eq!(db.read().schema_version().unwrap(), CURRENT_SCHEMA_VERSION);

        let empty = db
            .read()
            .get_chat(&ChatId::from("chat-empty"))
            .unwrap()
            .expect("empty chat exists");

        assert_eq!(empty.last_activity_at_ms, None);

        let active = db
            .read()
            .get_chat(&ChatId::from("chat-active"))
            .unwrap()
            .expect("active chat exists");

        assert_eq!(active.last_activity_at_ms, Some(7_500));

        let external = db
            .read()
            .get_chat(&ChatId::from("chat-external"))
            .unwrap()
            .expect("external chat exists");

        assert_eq!(external.last_activity_at_ms, Some(8_200));

        Ok(())
    })
    .unwrap();
}

#[test]
fn get_recent_user_prompts_dedups_consecutive_and_respects_limit() {
    let _ = Database::open_in_memory_and_hydrate(|db| {
        db.upsert_provider(&make_claude_provider("claude"), 1_000)?;
        db.upsert_workspace(&make_workspace("ws-1", "/repo", Some("claude")), None)?;
        db.upsert_chat(&make_chat("chat-1", "ws-1", Some("claude")))?;
        db.upsert_chat(&make_chat("chat-2", "ws-1", Some("claude")))?;

        let user = |id: &str, turn: u32, text: &str| {
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from(id),
                turn,
                text: text.to_string(),
                attachments: Vec::new(),
                references: None,
                created_at_ms: u64::from(turn) * 1000,
            }))
        };

        let assistant = |id: &str, turn: u32, text: &str| {
            TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                id: TranscriptItemId::from(id),
                turn,
                text: text.to_string(),
                images: None,
                async_questions: None,
                streaming: false,
                created_at_ms: u64::from(turn) * 1000 + 1,
            }))
        };

        db.append_transcript_items(
            &ChatId::from("chat-1"),
            0,
            &[
                user("u1", 1, "first prompt"),
                assistant("a1", 1, "reply 1"),
                user("u2", 2, "  second\nline two  "),
                user("u3", 3, "   "),
                user("u4", 4, "second\nline two"),
                user("u5", 5, "first prompt"),
                user("u6", 6, "latest prompt"),
                user("u7", 7, "latest prompt"),
            ],
        )?;

        db.append_transcript_items(&ChatId::from("chat-2"), 0, &[user("o1", 1, "other chat")])?;

        let all = db
            .read()
            .get_recent_user_prompts(&ChatId::from("chat-1"), 20)?;

        assert_eq!(
            all,
            vec![
                "first prompt".to_string(),
                "second\nline two".to_string(),
                "first prompt".to_string(),
                "latest prompt".to_string(),
            ]
        );

        let limited = db
            .read()
            .get_recent_user_prompts(&ChatId::from("chat-1"), 2)?;

        assert_eq!(
            limited,
            vec!["first prompt".to_string(), "latest prompt".to_string()]
        );

        assert!(
            db.read()
                .get_recent_user_prompts(&ChatId::from("chat-1"), 0)?
                .is_empty()
        );

        Ok(())
    })
    .unwrap();
}

#[test]
fn v11_to_v12_migration_adds_workspaces_removed_at_ms() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("migrate-v11-v12.sqlite");

    {
        let (db, ()) = Database::open_and_hydrate(&db_path, |db| {
            let ws = make_workspace("ws-v11", "/tmp/ws-v11", None);

            db.upsert_workspace(&ws, Some(0))?;

            Ok(())
        })
        .unwrap();

        drop(db);

        // Simulate a v11 database before workspaces.removed_at_ms existed.
        let raw = Connection::open(&db_path).unwrap();

        raw.execute_batch(
            "ALTER TABLE workspaces DROP COLUMN removed_at_ms; PRAGMA user_version = 11;",
        )
        .unwrap();
    }

    let _ = Database::open_and_hydrate(&db_path, |db| {
        assert_eq!(db.read().schema_version().unwrap(), CURRENT_SCHEMA_VERSION);

        let workspaces = db.read().list_workspaces().unwrap();

        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0].id, WorkspaceId::from("ws-v11"));
        assert!(db.read().list_removed_workspaces().unwrap().is_empty());

        Ok(())
    })
    .unwrap();
}

#[test]
fn remove_workspace_keep_data_hides_and_restores_all_child_records() {
    use nmd_storage::records::{GlobalSearchQuery, GlobalSearchScope};

    let dir = tempdir().unwrap();
    let db_path = dir.path().join("keep-data-workspace.sqlite");
    let cipher = SecretCipher::new(&[0x5Au8; 32]);

    let _ = Database::open_and_hydrate(&db_path, |db| {
        let mut ws = make_workspace("ws-keep", "/tmp/keep-data-repo", Some("prov-1"));

        ws.name = "Keep Data Repo".to_string();

        let provider = make_claude_provider("prov-1");

        db.upsert_provider(&provider, 1_000)?;
        db.upsert_workspace(&ws, Some(0))?;

        let mut chat = make_chat("chat-keep", "ws-keep", Some("prov-1"));

        chat.title = "Preserved Conversation".to_string();

        db.upsert_chat(&chat)?;

        let blob_id = BlobId::from("a".repeat(64));

        db.append_transcript_items(
            &chat.chat_id,
            0,
            &[TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u-keep"),
                turn: 1,
                text: "unique_preserved_needle in workspace transcript".to_string(),
                attachments: vec![BlobRef {
                    blob_id: blob_id.clone(),
                    media_type: "image/png".to_string(),
                    byte_length: 128,
                }],
                references: None,
                created_at_ms: 1_000,
            }))],
        )?;

        db.set_draft(
            &chat.chat_id,
            &StoredComposerDraft {
                text: "unsent draft text".to_string(),
                ..StoredComposerDraft::default()
            },
            1_100,
        )?;

        db.upsert_terminal(&TerminalRecord {
            id: TerminalId::from("term-keep"),
            workspace_id: ws.id.clone(),
            placement: TerminalPlacement::WorkspaceTab,
            profile_id: Some(TerminalProfileId::from("default")),
            cwd: ws.root_path.clone(),
            shell: "pwsh".to_string(),
            title: "Shell".to_string(),
            custom_title: None,
            hibernated: false,
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        })?;

        db.upsert_mcp_server(
            &McpServerConfig {
                id: McpServerId::from("mcp-global"),
                name: "global-mcp".to_string(),
                scope: McpServerScope::Global,
                workspace_id: None,
                enabled: true,
                updated_at_ms: 1_000,
                transport: McpTransportConfig::Stdio {
                    command: "npx".to_string(),
                    args: vec![],
                    env: vec![],
                    share_via_http: false,
                },
            },
            &cipher,
        )?;

        db.upsert_mcp_server(
            &McpServerConfig {
                id: McpServerId::from("mcp-ws"),
                name: "workspace-mcp".to_string(),
                scope: McpServerScope::Workspace,
                workspace_id: Some(ws.id.clone()),
                enabled: true,
                updated_at_ms: 1_000,
                transport: McpTransportConfig::Stdio {
                    command: "node".to_string(),
                    args: vec![],
                    env: vec![],
                    share_via_http: false,
                },
            },
            &cipher,
        )?;

        db.upsert_repo_script_trust(&RepoScriptTrustRecord {
            workspace_id: ws.id.clone(),
            target_key: "workspace-pretrust-scripts".to_string(),
            latest_hash: Some("hash-1".to_string()),
            previous_hashes: vec![],
            always_trust: true,
            approved_files: vec![],
            approved_at_ms: 1_000,
            updated_at_ms: 1_000,
        })?;

        // 1. Soft-remove keeping database data.
        assert!(db.remove_workspace_keep_data(&ws.id, 9_000)?);
        assert!(!db.remove_workspace_keep_data(&ws.id, 9_500)?);

        // Active views and global search hide the removed workspace and its child records.
        assert!(db.read().list_workspaces()?.is_empty());
        assert_eq!(db.read().list_removed_workspaces()?.len(), 1);
        assert!(db.read().list_chats(&ChatListFilter::default())?.is_empty());
        assert!(db.read().list_terminals()?.is_empty());
        assert!(db.read().list_drafts()?.is_empty());
        assert!(db.read().list_repo_script_trusts(None)?.is_empty());

        let active_mcp = db.read().list_mcp_servers(&cipher)?;

        assert_eq!(active_mcp.len(), 1);
        assert_eq!(active_mcp[0].id, McpServerId::from("mcp-global"));

        let stats = db.read().get_storage_stats()?;

        assert_eq!(stats.workspace_count, 0);
        assert_eq!(stats.transcript_item_count, 1);

        // Blobs referenced by preserved transcripts stay protected from orphan GC.
        assert!(db.read().list_referenced_blob_ids()?.contains(&blob_id));

        let hidden_search = db.read().global_search(&GlobalSearchQuery {
            raw_query: "unique_preserved_needle".to_string(),
            scope: GlobalSearchScope::All,
            ..GlobalSearchQuery::default()
        })?;

        assert!(hidden_search.workspaces.is_empty());
        assert!(hidden_search.conversations.is_empty());

        // Targeted workspace reads still see every preserved record.
        assert_eq!(
            db.read()
                .list_chats(&ChatListFilter {
                    workspace_id: Some(ws.id.clone()),
                    include_archived: true,
                    ..ChatListFilter::default()
                })?
                .len(),
            1
        );
        assert_eq!(db.read().list_workspace_terminals(&ws.id)?.len(), 1);
        assert_eq!(db.read().list_workspace_drafts(&ws.id)?.len(), 1);
        assert_eq!(
            db.read().list_workspace_mcp_servers(&ws.id, &cipher)?.len(),
            1
        );
        assert_eq!(
            db.read()
                .list_workspace_repo_script_trusts(&ws.id, None)?
                .len(),
            1
        );

        // 2. Restore the workspace and verify all child data & search immediately reappear.
        let mut restored_ws = ws.clone();

        restored_ws.name = "Restored Repo".to_string();
        restored_ws.updated_at_ms = 10_000;

        assert!(db.restore_workspace(&restored_ws)?);

        let active_workspaces = db.read().list_workspaces()?;

        assert_eq!(active_workspaces.len(), 1);
        assert_eq!(active_workspaces[0].id, ws.id);
        assert_eq!(active_workspaces[0].name, "Restored Repo");
        assert!(db.read().list_removed_workspaces()?.is_empty());
        assert_eq!(db.read().list_chats(&ChatListFilter::default())?.len(), 1);
        assert_eq!(db.read().list_terminals()?.len(), 1);
        assert_eq!(db.read().list_drafts()?.len(), 1);
        assert_eq!(db.read().list_mcp_servers(&cipher)?.len(), 2);
        assert_eq!(db.read().list_repo_script_trusts(None)?.len(), 1);

        let restored_search = db.read().global_search(&GlobalSearchQuery {
            raw_query: "unique_preserved_needle".to_string(),
            scope: GlobalSearchScope::All,
            ..GlobalSearchQuery::default()
        })?;

        assert_eq!(restored_search.conversations.len(), 1);
        assert_eq!(restored_search.conversations[0].chat_id, chat.chat_id);

        // 3. Hard delete purges everything permanently.
        let deleted_chats = db.delete_workspace(&ws.id)?;

        assert_eq!(deleted_chats, vec![chat.chat_id]);
        assert!(db.read().list_workspaces()?.is_empty());
        assert!(db.read().list_removed_workspaces()?.is_empty());
        assert!(db.read().list_referenced_blob_ids()?.is_empty());

        Ok(())
    })
    .unwrap();
}
