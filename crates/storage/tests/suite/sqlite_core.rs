use std::collections::HashSet;
use std::slice;

use nmd_base::id::{
    BackgroundTaskId, BlobId, DeviceId, ExternalChatId, HtmlRenderId, McpServerId, ProviderId,
    SubagentId, TerminalId, TerminalProfileId, TranscriptItemId,
};
use nmd_protocol::chat::{
    BackgroundTask, BackgroundTaskItem, BackgroundTaskStatus, BackgroundTaskType, ChatTurnMetrics,
    FileReference, FileReferenceType, HtmlRenderRef, PendingNativeFork, StoredComposerDraft,
    SubagentItem, SubagentStatus, SubagentSummary, ToolCallStatus, TranscriptItem,
    TurnCheckpointRecord,
};
use nmd_protocol::fixtures::{assistant_msg_at, html_tool_call_at};
use nmd_protocol::provider::{DiscoveredProviderModel, ProviderType};
use nmd_protocol::remote::{
    RemoteCapabilityScopes, RemoteDevicePlatform, RemotePushEnvironment, RemotePushType,
};
use nmd_protocol::trust::RepoScriptFileDigest;
use nmd_protocol::workspace::ExternalChatSource;
use nmd_storage::mcp::{
    McpKeyValueEntry, McpManagedLaunch, McpServerConfig, McpServerScope, McpTransportConfig,
};
use nmd_storage::preferences::{LocalePreference, ThemePreference, create_default_preferences};
use nmd_storage::provider::{HarnessOptions, ProviderConfig};
use nmd_storage::records::{
    ChatDeleteOptions, ChatListFilter, ChatRecordUpdate, ExternalChatCacheRecord,
    RemoteDeviceHandshakeUpdate, RemoteDevicePushUpdate, RepoScriptTrustRecord,
    StoredRemoteHostConfig, StoredRemoteOutboundPeer, StoredRemotePairedDevice,
    StoredWebTransportCert, TerminalPlacement, TerminalRecord,
};
use nmd_storage::secret_cipher::SecretCipher;
use nmd_storage::{CURRENT_SCHEMA_VERSION, Database, StorageError};
use rusqlite::Connection;
use serde_json::json;
use tempfile::tempdir;

use super::sqlite_fixtures::{
    make_background_task, make_blob_ref, make_chat, make_claude_provider, make_secret_env,
    make_stdio_mcp, make_subagent_summary, make_user_item, make_workspace,
};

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
    let (db, version) = Database::open_with_init(&fresh_path, |tx| tx.read().schema_version())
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
    let _ = Database::open_in_memory_with_init(|db| {
        let cipher = SecretCipher::ephemeral();
        let mut provider = make_claude_provider("claude-custom");

        provider.env = vec![make_secret_env(
            "env-1",
            "ANTHROPIC_API_KEY",
            "sk-ant-secret",
        )];

        provider = db
            .save_provider_with_secrets(&provider, &cipher, 100)?
            .sanitized;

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
        )?;

        {
            let rx = db.read();
            let single_cached = rx
                .get_provider_model_cache(&provider.id)?
                .expect("cached models for provider");
            assert_eq!(single_cached.len(), 1);
            assert_eq!(single_cached[0].slug, "claude-opus-4-6");
            assert!(
                rx.get_provider_model_cache(&ProviderId::from("missing-provider"))?
                    .is_none()
            );

            // Verify secret decryption with matching AAD succeeds.
            let resolved = rx.resolve_provider_secrets(&provider, &cipher)?;
            assert_eq!(resolved.env_vars.len(), 1);
            assert_eq!(resolved.env_vars[0].value, "sk-ant-secret");
            assert!(!resolved.env_vars[0].unreadable_secret);
        }

        let ws = make_workspace("ws-1", "/repo/one", Some("claude-custom"));
        db.upsert_workspace(&ws, None)?;
        let chat = make_chat("chat-1", "ws-1", Some("claude-custom"));
        db.upsert_chat(&chat)?;

        // Deleting provider cascades provider_secrets + model cache and nulls workspace/chat refs.
        assert!(db.delete_provider(&provider.id)?);
        let rx = db.read();

        assert!(
            rx.resolve_provider_secrets(&provider, &cipher)?
                .env_vars
                .is_empty()
        );
        assert!(rx.list_provider_model_caches()?.is_empty());
        assert!(rx.get_provider_model_cache(&provider.id)?.is_none());
        assert_eq!(rx.get_workspace(&ws.id)?.unwrap().default_provider_id, None);
        assert_eq!(rx.get_chat(&chat.chat_id)?.unwrap().provider_id, None);

        Ok(())
    })
    .unwrap();
}

#[test]
fn global_secrets_are_stored_separately_and_bound_with_global_aad() {
    let _ = Database::open_in_memory_with_init(|db| {
        let cipher = SecretCipher::ephemeral();
        let submitted = vec![make_secret_env("g-1", "GLOBAL_TOKEN", "tok-999")];

        let redacted = db.save_global_env_with_secrets(&submitted, &cipher, 100)?;
        assert_eq!(redacted.len(), 1);
        assert!(redacted[0].value.is_empty());
        assert_eq!(redacted[0].redacted, Some(true));

        let resolved = db.read().resolve_global_env(&cipher)?;
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].value, "tok-999");

        // Decryption with a different key must fail cleanly as unreadable_secret.
        let wrong_cipher = SecretCipher::ephemeral();
        assert!(db.read().resolve_global_env(&wrong_cipher)?[0].unreadable_secret);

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
        let (db, ()) = Database::open_with_init(&db_path, |db| {
            db.upsert_workspace(&ws, None)?;
            db.upsert_mcp_server(&http_server, &cipher)?;
            assert_eq!(
                db.read().list_mcp_servers(&cipher)?,
                vec![http_server.clone()]
            );

            // Duplicate global name violates unique index.
            let dup_global = McpServerConfig {
                id: McpServerId::from("mcp-http-dup"),
                ..http_server.clone()
            };

            assert!(
                db.upsert_mcp_server(&dup_global, &cipher)
                    .expect_err("duplicate global name must fail")
                    .is_constraint_violation()
            );

            // Invalid scope/workspace_id combination violates CHECK constraint.
            let bad_scope =
                make_stdio_mcp("mcp-bad", "Bad", McpServerScope::Workspace, None, "node");

            assert!(
                db.upsert_mcp_server(&bad_scope, &cipher)
                    .expect_err("invalid scope must fail")
                    .is_constraint_violation()
            );

            Ok(())
        })
        .unwrap();
        drop(db);
    }

    // Verify raw config_json in SQLite does not contain plaintext secret.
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
            Database::open_with_init(&db_path, |db| db.delete_mcp_server(&http_server.id)).unwrap();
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
    let _ = Database::open_in_memory_with_init(|db| {
        db.upsert_workspace(&make_workspace("ws-tr", "/repo/tr", None), None)?;
        let chat = make_chat("chat-tr", "ws-tr", None);
        db.upsert_chat(&chat)?;

        let blob_a = BlobId::from("a".repeat(64));
        let blob_b = BlobId::from("b".repeat(64));
        let blob_draft = BlobId::from("c".repeat(64));
        let render_id = HtmlRenderId::from("d".repeat(64));

        let items = [
            (
                0,
                make_user_item(
                    "u1",
                    1,
                    "First",
                    vec![make_blob_ref(&blob_a, "image/png", 128)],
                    10,
                ),
            ),
            (
                2,
                html_tool_call_at(
                    "t1",
                    1,
                    ToolCallStatus::Completed,
                    "html_render",
                    Some(HtmlRenderRef {
                        render_id: render_id.clone(),
                        title: "Chart".to_string(),
                        height: 300,
                        byte_length: 400,
                    }),
                    None,
                    15,
                ),
            ),
            (5, assistant_msg_at("a1", 1, "Reply 1", true, 20)),
            (
                10,
                make_user_item(
                    "u2",
                    2,
                    "Second",
                    vec![make_blob_ref(&blob_b, "image/png", 256)],
                    30,
                ),
            ),
        ];

        // Insert with sparse seqs (0, 2, 5, 10) to verify cursor pagination handles gaps cleanly.
        for (seq, item) in &items {
            db.upsert_transcript_item(&chat.chat_id, *seq, item)?;
        }

        // Save draft with attachment + file ref; draft blob must appear in GC references.
        let draft = StoredComposerDraft {
            text: "unsent".to_string(),
            attachments: vec![make_blob_ref(&blob_draft, "image/webp", 64)],
            references: vec![FileReference {
                relative_path: "src/lib.rs".to_string(),
                absolute_path: "/repo/tr/src/lib.rs".to_string(),
                reference_type: FileReferenceType::File,
            }],
        };
        db.set_draft(&chat.chat_id, &draft, 50)?;

        {
            let rx = db.read();
            assert_eq!(rx.get_draft(&chat.chat_id)?, Some(draft));
            assert_eq!(
                rx.list_referenced_blob_ids()?,
                HashSet::from([blob_a.clone(), blob_b, blob_draft.clone()])
            );
            assert_eq!(
                rx.list_referenced_html_render_ids()?,
                HashSet::from([render_id])
            );

            // Cursor pagination over sparse seqs (0, 2, 5, 10).
            let tail = rx.get_transcript_tail(&chat.chat_id, 2)?;

            assert_eq!(
                (
                    tail.items.len(),
                    tail.first_seq,
                    tail.last_seq,
                    tail.has_more_before,
                    tail.total_items
                ),
                (2, Some(5), Some(10), true, 4)
            );

            let prev = rx.get_transcript_page_before(&chat.chat_id, tail.first_seq.unwrap(), 2)?;

            assert_eq!(
                (
                    prev.items.len(),
                    prev.first_seq,
                    prev.last_seq,
                    prev.has_more_before
                ),
                (2, Some(0), Some(2), false)
            );
        }

        // Truncate from seq 5 drops a1 & u2 and removes blob_b while keeping blob_a + draft.
        assert_eq!(db.truncate_transcript_from_seq(&chat.chat_id, 5)?, 2);
        assert_eq!(
            db.read().list_referenced_blob_ids()?,
            HashSet::from([blob_a, blob_draft])
        );

        Ok(())
    })
    .unwrap();
}

#[test]
fn app_state_salvages_valid_fields_when_one_field_is_corrupted() {
    let _ = Database::open_in_memory_with_init(|db| {
        let mut prefs = create_default_preferences();
        prefs.theme = ThemePreference::Light;
        prefs.font_size = 18.0;
        prefs.locale = LocalePreference::ZhCn;
        db.set_preferences(&prefs, 100)?;

        // Corrupt a single field (`fontSize`) directly in SQLite.
        let mut raw = db.read().get_app_state_raw("preferences")?.unwrap();
        raw.as_object_mut()
            .unwrap()
            .insert("fontSize".to_string(), json!("not-a-number"));
        db.set_app_state_json("preferences", &raw, 101)?;
        let recovered = db.read().get_preferences()?;

        // Corrupted field falls back to default while other user settings survive intact.
        assert_eq!(recovered.font_size, create_default_preferences().font_size);
        assert_eq!(recovered.theme, ThemePreference::Light);
        assert_eq!(recovered.locale, LocalePreference::ZhCn);

        Ok(())
    })
    .unwrap();
}

#[test]
fn chat_backend_meta_fork_subagent_rebind_and_tombstones() {
    let _ = Database::open_in_memory_with_init(|db| {
        let provider = ProviderConfig {
            options: HarnessOptions {
                allow_bypass_permissions: true,
                ..HarnessOptions::default_for(ProviderType::Codex)
            },
            sort_order: 2,
            ..ProviderConfig::test("codex", "Codex", ProviderType::Codex)
        };
        db.upsert_provider(&provider, 10)?;

        let ws = make_workspace("ws-fork", "/repo/fork", Some("codex"));
        db.upsert_workspace(&ws, None)?;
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

        db.upsert_chat(&source)?;
        assert_eq!(
            db.read().get_chat(&source.chat_id)?.unwrap().backend_meta,
            source.backend_meta
        );

        // Seed transcript with subagent + background task and test fork + rebind.
        let sub_id = SubagentId::from("sub-old");
        let new_sub_id = SubagentId::from("sub-new");
        let bg_id = BackgroundTaskId::from("bg-1");
        let sub_blob = BlobId::from("e".repeat(64));

        let sub_summary = SubagentSummary {
            label: "Explorer".to_string(),
            status: SubagentStatus::Completed,
            settled_at_ms: Some(150),
            tokens: Some(500),
            tool_count: Some(3),
            last_message: Some("Done".to_string()),
            can_stop: false,
            ..make_subagent_summary("sub-old", None)
        };
        db.upsert_chat_subagent(&source.chat_id, &sub_summary, Some(150))?;

        db.upsert_subagent_item(
            &source.chat_id,
            &sub_id,
            0,
            &make_user_item(
                "sub-u1",
                1,
                "Inspect",
                vec![make_blob_ref(&sub_blob, "image/png", 99)],
                110,
            ),
        )?;

        db.rebind_subagent_id(&source.chat_id, &sub_id, &new_sub_id)?;

        assert_eq!(
            db.read()
                .get_subagent_tail(&source.chat_id, &new_sub_id, 10)?
                .items
                .len(),
            1
        );
        assert!(db.read().list_referenced_blob_ids()?.contains(&sub_blob));

        let bg_task = BackgroundTask {
            command: Some("cargo test".to_string()),
            cwd: Some("/repo/fork".to_string()),
            settled_at_ms: Some(180),
            duration_ms: Some(60),
            exit_code: Some(0),
            summary: Some("passed".to_string()),
            ..make_background_task(
                "bg-1",
                "bg-g1",
                1,
                "cargo test",
                BackgroundTaskStatus::Completed,
                120,
            )
        };
        db.upsert_chat_background_task(&source.chat_id, &bg_task, Some(180))?;

        let rebound_summary = SubagentSummary {
            subagent_id: new_sub_id,
            ..sub_summary
        };

        db.replace_transcript(
            &source.chat_id,
            &[
                TranscriptItem::Subagent(Box::new(SubagentItem {
                    id: TranscriptItemId::from("item-sub"),
                    summary: rebound_summary,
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
        )?;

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

        assert_eq!(db.fork_chat_record(&forked, &source.chat_id, 1)?, 2);
        assert_eq!(db.read().list_chat_subagents(&forked.chat_id)?.len(), 1);
        assert_eq!(
            db.read().list_chat_background_tasks(&forked.chat_id)?.len(),
            1
        );

        // Deleting source sets forked.parent_chat_id to NULL and records tombstone.
        assert!(db.delete_chat(&source.chat_id, &ChatDeleteOptions::default())?);

        {
            let rx = db.read();
            assert!(rx.is_chat_deleted(ProviderType::Codex, &source.external_chat_id)?);
            assert_eq!(rx.get_chat(&forked.chat_id)?.unwrap().parent_chat_id, None);
            assert!(rx.list_referenced_blob_ids()?.contains(&sub_blob));
        }

        // Patch chat title via dynamic update_chat.
        let updated = db
            .update_chat(
                &forked.chat_id,
                &ChatRecordUpdate {
                    title: Some("Renamed Fork".to_string()),
                    ..ChatRecordUpdate::default()
                },
            )?
            .unwrap();
        assert_eq!(updated.title, "Renamed Fork");
        assert_eq!(
            db.read()
                .list_chats(&ChatListFilter {
                    workspace_id: Some(ws.id),
                    ..ChatListFilter::default()
                })?
                .len(),
            1
        );

        Ok(())
    })
    .unwrap();
}

#[test]
fn repo_trust_external_cache_and_remote_tables_roundtrip() {
    let _ = Database::open_in_memory_with_init(|db| {
        let ws = make_workspace("ws-misc", "/repo/misc", None);
        db.upsert_workspace(&ws, None)?;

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
        db.upsert_repo_script_trust(&trust)?;

        assert_eq!(
            db.read()
                .get_repo_script_trust(&ws.id, "workspace_pretrust")?,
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
        db.upsert_external_chat_cache(slice::from_ref(&cache))?;

        assert_eq!(
            db.read().find_external_chat_cache_by_external_id(
                ProviderType::Claude,
                &cache.external_chat_id
            )?,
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
        db.upsert_remote_host_config(&host)?;
        assert_eq!(db.read().get_remote_host_config()?, Some(host));

        let web_device = StoredRemotePairedDevice {
            app_version: "3.0.0-web".to_string(),
            paired_at_ms: 150,
            last_seen_at_ms: 150,
            last_hello_ms: 150,
            ..StoredRemotePairedDevice::test(
                "fedcba9876543210",
                "pub-web",
                "Chrome on macOS",
                RemoteDevicePlatform::Web,
            )
        };
        db.upsert_remote_paired_device(&web_device)?;

        assert_eq!(
            db.read()
                .get_remote_paired_device(&web_device.device_id)?
                .unwrap()
                .platform,
            RemoteDevicePlatform::Web
        );

        let device = StoredRemotePairedDevice {
            push_environment: Some(RemotePushEnvironment::Production),
            push_types: vec![RemotePushType::TurnFinished],
            ..StoredRemotePairedDevice::test(
                "0123456789abcdef",
                "pub-client",
                "iPhone",
                RemoteDevicePlatform::Ios,
            )
        };
        db.upsert_remote_paired_device(&device)?;

        let handshake = |name: &str, seen: u64, hello: u64| RemoteDeviceHandshakeUpdate {
            device_id: device.device_id.clone(),
            name: name.to_string(),
            platform: RemoteDevicePlatform::Ios,
            app_version: "1.1.0".to_string(),
            last_seen_at_ms: seen,
            last_hello_ms: hello,
        };

        assert!(db.update_remote_paired_device_handshake(&handshake("iPhone Pro", 200, 200))?);
        // Replayed or stale hello_ms must be rejected atomically without regressing last_hello_ms.
        assert!(!db.update_remote_paired_device_handshake(&handshake("Replay", 201, 200))?);
        assert!(!db.update_remote_paired_device_handshake(&handshake("Stale", 202, 150))?);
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
            })?
        );
        assert_eq!(
            db.read()
                .find_remote_paired_device_by_public_key("pub-client")?
                .unwrap()
                .name,
            "iPhone Pro"
        );

        let read_only = RemoteCapabilityScopes::read_only();
        assert!(db.update_remote_paired_device_scopes(&device.device_id, read_only)?);
        assert!(!db.update_remote_paired_device_scopes(&device.device_id, read_only)?);
        assert_eq!(
            db.read()
                .get_remote_paired_device(&device.device_id)?
                .unwrap()
                .scopes,
            read_only
        );

        let outbound = StoredRemoteOutboundPeer {
            host_id: DeviceId::from("1111222233334444"),
            host_public_key_b64: "pub-peer-host".to_string(),
            host_name: "Studio Mac".to_string(),
            platform: RemoteDevicePlatform::Macos,
            app_version: "3.9.0".to_string(),
            lan_addresses: vec!["192.168.1.25:47470".to_string()],
            lan_wt_cert_hashes: Vec::new(),
            lan_wss_urls: vec!["wss://studio.local/v3".to_string()],
            relay_url: Some("https://relay.example.com".to_string()),
            relay_fallback_urls: vec!["https://relay-fb.example.com".to_string()],
            relay_access_key_enc: Some(vec![1, 2, 3, 4]),
            paired_at_ms: 500,
            last_connected_at_ms: 600,
            last_sent_hello_ms: 601,
        };
        db.upsert_remote_outbound_peer(&outbound)?;

        assert_eq!(
            db.read().get_remote_outbound_peer(&outbound.host_id)?,
            Some(outbound.clone())
        );
        assert_eq!(db.read().list_remote_outbound_peers()?.len(), 1);
        assert!(db.delete_remote_outbound_peer(&outbound.host_id)?);
        assert!(db.read().list_remote_outbound_peers()?.is_empty());

        Ok(())
    })
    .unwrap();
}

#[test]
fn terminals_crud_promote_rebind_and_foreign_key_cascades() {
    let _ = Database::open_in_memory_with_init(|db| {
        let workspace = make_workspace("ws-term", "/repo/term", None);
        let chat_a = make_chat("chat-a", "ws-term", None);
        let chat_b = make_chat("chat-b", "ws-term", None);
        db.upsert_workspace(&workspace, None)?;
        db.upsert_chat(&chat_a)?;
        db.upsert_chat(&chat_b)?;

        let tab = TerminalRecord {
            profile_id: Some(TerminalProfileId::from("detected:pwsh")),
            ..TerminalRecord::test(
                "term-tab-1",
                "ws-term",
                TerminalPlacement::WorkspaceTab,
                "/repo/term",
                "pwsh",
                "PowerShell 7",
            )
        };

        let drawer = TerminalRecord {
            custom_title: Some("  Dev Server  ".to_string()),
            created_at_ms: 110,
            updated_at_ms: 110,
            ..TerminalRecord::test(
                "term-drawer-1",
                "ws-term",
                TerminalPlacement::ChatDrawer {
                    chat_id: chat_a.chat_id.clone(),
                    open: true,
                },
                "/repo/term",
                "zsh",
                "zsh",
            )
        };

        db.upsert_terminal(&tab)?;
        db.upsert_terminal(&drawer)?;

        {
            let rx = db.read();
            assert_eq!(rx.list_terminals()?.len(), 2);
            assert_eq!(rx.list_workspace_terminals(&workspace.id)?.len(), 2);

            let loaded_drawer = rx.get_chat_drawer(&chat_a.chat_id)?.unwrap();
            assert_eq!(loaded_drawer.id, drawer.id);
            assert_eq!(loaded_drawer.custom_title.as_deref(), Some("Dev Server"));
            assert!(loaded_drawer.placement.is_drawer_open());
        }

        // Unique index prevents attaching a second drawer to the same chat.
        let duplicate_drawer = TerminalRecord {
            id: TerminalId::from("term-drawer-dup"),
            ..drawer.clone()
        };
        assert!(db.upsert_terminal(&duplicate_drawer).is_err());

        // Meta, rename, hibernation, and drawer-open updates.
        assert!(db.update_terminal_meta(&tab.id, "cargo test", "/repo/term/sub", "pwsh", 200)?);
        assert!(db.rename_terminal(&tab.id, Some("Build Shell"), 210)?);
        assert!(db.set_terminal_hibernated(&tab.id, true, 220)?);
        assert!(!db.set_terminal_drawer_open(&tab.id, true, 230)?);
        assert!(db.set_terminal_drawer_open(&drawer.id, false, 240)?);

        let updated_tab = db.read().get_terminal(&tab.id)?.unwrap();
        assert_eq!(updated_tab.title, "cargo test");
        assert_eq!(updated_tab.cwd, "/repo/term/sub");
        assert_eq!(updated_tab.custom_title.as_deref(), Some("Build Shell"));
        assert!(updated_tab.hibernated);

        // Rebinding chat drawer migrates ownership seamlessly (e.g. /new or /clear).
        assert!(db.rebind_chat_drawer(&chat_a.chat_id, &chat_b.chat_id, 250)?);
        assert!(db.read().get_chat_drawer(&chat_a.chat_id)?.is_none());
        assert_eq!(
            db.read().get_chat_drawer(&chat_b.chat_id)?.unwrap().id,
            drawer.id
        );

        // Deleting chat_b cascades its attached drawer while keeping standalone tabs intact.
        db.delete_chat(&chat_b.chat_id, &ChatDeleteOptions::default())?;
        assert!(db.read().get_terminal(&drawer.id)?.is_none());
        assert!(db.read().get_terminal(&tab.id)?.is_some());

        // Promoting a drawer clears chat_id and drawer_open without losing the record.
        let drawer_2 = TerminalRecord {
            id: TerminalId::from("term-drawer-2"),
            placement: TerminalPlacement::ChatDrawer {
                chat_id: chat_a.chat_id.clone(),
                open: true,
            },
            ..drawer
        };
        db.upsert_terminal(&drawer_2)?;
        assert!(db.promote_drawer_to_tab(&drawer_2.id, 300)?);

        let promoted = db.read().get_terminal(&drawer_2.id)?.unwrap();
        assert_eq!(promoted.placement, TerminalPlacement::WorkspaceTab);
        assert_eq!(promoted.created_at_ms, 300);

        // Deleting the workspace cascades all remaining workspace terminals.
        db.delete_workspace(&workspace.id)?;
        assert!(db.read().list_terminals()?.is_empty());

        Ok(())
    })
    .unwrap();
}
