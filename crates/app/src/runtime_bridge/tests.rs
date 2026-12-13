//! Unit and integration tests for `RuntimeBridge` startup option reconciliation and SQLite migration.

use nmd_protocol::chat::{BackgroundTask, ChatConfigOptionType, ConfigSelectOption};
use nmd_protocol::id::{BackgroundTaskId, ExternalChatId};
use nmd_protocol::provider::{
    AcpProviderOptions, AntigravityProviderOptions, ProviderModelSettings, ProviderOptions,
};
use nmd_runtime::load_background_task_output_blocking;
use nmd_storage::records::ChatRecordPatch;
use tempfile::TempDir;

use super::session_startup::*;
use super::*;

fn sample_antigravity_live_options() -> Vec<ChatConfigOption> {
    vec![
        ChatConfigOption {
            id: "mode".to_string(),
            name: "Mode".to_string(),
            category: Some("mode".to_string()),
            description: None,
            option_type: ChatConfigOptionType::Select,
            current_value: "default".to_string(),
            options: vec![
                ConfigSelectOption {
                    value: "default".to_string(),
                    name: "Default".to_string(),
                    description: None,
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: "accept-edits".to_string(),
                    name: "Accept edits".to_string(),
                    description: None,
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: "auto".to_string(),
                    name: "Auto".to_string(),
                    description: None,
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: "plan".to_string(),
                    name: "Plan".to_string(),
                    description: None,
                    is_custom: None,
                    is_favorite: None,
                },
            ],
        },
        ChatConfigOption {
            id: "model".to_string(),
            name: "Model".to_string(),
            category: Some("model".to_string()),
            description: None,
            option_type: ChatConfigOptionType::Select,
            current_value: "gemini-4-neon".to_string(),
            options: vec![
                ConfigSelectOption {
                    value: "gemini-4-neon".to_string(),
                    name: "Gemini 4 Neon".to_string(),
                    description: None,
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: "claude-opus-5-5".to_string(),
                    name: "Claude Opus 5.5".to_string(),
                    description: None,
                    is_custom: None,
                    is_favorite: None,
                },
            ],
        },
    ]
}

#[test]
fn startup_targets_reconcile_antigravity_defaults_imported_models_and_acp_safety() {
    let antigravity = ProviderConfig {
        id: ProviderId::from("antigravity"),
        name: "Antigravity".to_string(),
        icon: "antigravity".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: true,
        options: ProviderOptions::Antigravity(AntigravityProviderOptions {
            binary_path: String::new(),
            allow_bypass_permissions: true,
            auto_allow_mcp_in_auto_mode: false,
            extra_args: Vec::new(),
            debug_log: false,
            custom_api: None,
        }),
        env: Vec::new(),
        models: Some(ProviderModelSettings {
            default_mode: None,
            default_model: Some("claude-opus-5-5".to_string()),
            ..ProviderModelSettings::default()
        }),
        prompt_cache_ttl: None,
        sort_order: 0,
    };

    let live = sample_antigravity_live_options();

    // Imported Antigravity chat with no saved mode and suffixed model slug resolves to
    // effective Auto mode and base model slug without dispatching an invalid suffixed slug.
    let imported = PreStartChatOptions {
        saved_mode: None,
        saved_model: Some("gemini-4-neon-xhigh".to_string()),
        saved_thought_level: None,
    };

    assert_eq!(
        resolve_startup_mode_target(&antigravity, &imported, &live).as_deref(),
        Some("auto")
    );
    assert_eq!(
        resolve_startup_model_target(&antigravity, &imported, &live).as_deref(),
        Some("gemini-4-neon")
    );

    // Legacy saved "ask" normalizes to Antigravity's real "default" mode.
    let legacy_ask = PreStartChatOptions {
        saved_mode: Some("ask".to_string()),
        saved_model: None,
        saved_thought_level: None,
    };

    assert_eq!(
        resolve_startup_mode_target(&antigravity, &legacy_ask, &live).as_deref(),
        Some("default")
    );
    assert_eq!(
        resolve_startup_model_target(&antigravity, &legacy_ask, &live).as_deref(),
        Some("claude-opus-5-5")
    );

    // Generic ACP provider with unsupported saved mode skips dispatching invalid mode ID.
    let generic_acp = ProviderConfig {
        id: ProviderId::from("opencode"),
        name: "OpenCode".to_string(),
        icon: "opencode".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: false,
        options: ProviderOptions::Acp(AcpProviderOptions {
            preset: Some("opencode".to_string()),
            command: "opencode".to_string(),
            args: vec!["acp".to_string()],
            debug_log: false,
            custom_api: None,
        }),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 5,
    };

    let unsupported_mode = PreStartChatOptions {
        saved_mode: Some("nonexistent-mode".to_string()),
        saved_model: None,
        saved_thought_level: None,
    };

    assert_eq!(
        resolve_startup_mode_target(&generic_acp, &unsupported_mode, &live),
        None
    );

    // Client-side full-access mode is always permitted even when not listed in live options.
    let full_access = PreStartChatOptions {
        saved_mode: Some("full-access".to_string()),
        saved_model: None,
        saved_thought_level: None,
    };

    assert_eq!(
        resolve_startup_mode_target(&antigravity, &full_access, &live).as_deref(),
        Some("full-access")
    );
}

#[test]
fn background_task_output_loader_reads_direct_file_uri_and_preview_fallback() {
    let dir = tempfile::tempdir().expect("tempdir");
    let log_path = dir.path().join("task-101.log");

    fs::write(&log_path, "line 1\nline 2\n").expect("write log");

    use nmd_protocol::chat::{BackgroundTaskKind, BackgroundTaskStatus};

    let direct_task = BackgroundTask {
        task_id: BackgroundTaskId::from("conv-1/task-101"),
        group_id: "default".to_string(),
        turn: 1,
        task_kind: BackgroundTaskKind::Command,
        label: "Run tests".to_string(),
        command: Some("cargo test".to_string()),
        cwd: Some(dir.path().to_string_lossy().to_string()),
        status: BackgroundTaskStatus::Completed,
        started_at_ms: 100,
        settled_at_ms: Some(200),
        duration_ms: Some(100),
        exit_code: Some(0),
        progress: None,
        summary: None,
        error: None,
        output_preview: Some("fallback preview".to_string()),
        output_file: Some(log_path.to_string_lossy().to_string()),
        resource_links: None,
        parent_tool_call_id: None,
        parent_subagent_id: None,
        can_stop: Some(false),
        has_output: Some(true),
        is_daemon: Some(false),
    };

    let snap = load_background_task_output_blocking(ChatId::from("c-1"), direct_task, None);

    assert_eq!(snap.chunks.len(), 1);
    assert!(snap.chunks[0].text.contains("line 1\nline 2"));

    let uri = format!(
        "file:///{}",
        log_path
            .to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches('/')
    );

    let mut uri_task = snap.summary.clone();

    uri_task.output_file = Some(uri);

    let uri_snap = load_background_task_output_blocking(ChatId::from("c-1"), uri_task, None);

    assert_eq!(uri_snap.chunks.len(), 1);
    assert!(uri_snap.chunks[0].text.contains("line 2"));

    let mut fallback_task = uri_snap.summary.clone();

    fallback_task.output_file = Some("missing-file.log".to_string());

    let fallback_snap =
        load_background_task_output_blocking(ChatId::from("c-1"), fallback_task, None);

    assert_eq!(fallback_snap.chunks.len(), 1);
    assert_eq!(fallback_snap.chunks[0].text, "fallback preview");
}

#[tokio::test]
async fn startup_model_switch_failure_aborts_explicit_and_default_models_but_tolerates_stale_saved_model()
 {
    use nmd_protocol::mcp::McpServerConfig;
    use nmd_protocol::provider::{ClaudeProviderOptions, CustomModelEntry};
    use nmd_runtime::agent_client::{BoxFuture, ChatSessionStart, PromptOutcome, PromptSubmission};
    use nmd_runtime::error::RuntimeError;
    use nmd_runtime::test_support::{TestAgentClient, simple_client_factory};

    struct RejectingModelClient {
        reject_error: Arc<Mutex<Option<(bool, String)>>>,
        model_calls: Arc<Mutex<Vec<String>>>,
    }

    impl TestAgentClient for RejectingModelClient {
        fn start_chat(
            &self,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
            Box::pin(async {
                Ok(ChatSessionStart {
                    external_chat_id: ExternalChatId::from("ext-claude-1"),
                    config_options: vec![ChatConfigOption::select(
                        "model",
                        "Model",
                        "default",
                        vec![ConfigSelectOption::new("default", "Default (recommended)")],
                    )],
                    commands: Vec::new(),
                })
            })
        }

        fn load_chat(
            &self,
            _external_chat_id: ExternalChatId,
            cwd: String,
            additional_dirs: Vec<String>,
            mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
            self.start_chat(cwd, additional_dirs, mcp_servers)
        }

        fn fork_chat(
            &self,
            _source_external_chat_id: ExternalChatId,
            cwd: String,
            additional_dirs: Vec<String>,
            mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
            self.start_chat(cwd, additional_dirs, mcp_servers)
        }

        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, RuntimeError>> {
            Box::pin(async {
                Err(RuntimeError::internal(
                    "send_prompt must not be invoked when startup model switch fails",
                ))
            })
        }

        fn set_config_option(
            &self,
            _external_chat_id: ExternalChatId,
            config_id: String,
            value: String,
        ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, RuntimeError>> {
            let reject_error = Arc::clone(&self.reject_error);
            let model_calls = Arc::clone(&self.model_calls);

            Box::pin(async move {
                if config_id.eq_ignore_ascii_case("model") {
                    model_calls.lock().push(value.clone());

                    if let Some((is_auth, msg)) = reject_error.lock().clone() {
                        return Err(if is_auth {
                            RuntimeError::auth_required(msg)
                        } else {
                            RuntimeError::internal(msg)
                        });
                    }
                }

                Ok(Vec::new())
            })
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let db = Database::open_in_memory().expect("db");
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));

    let html_renders =
        Arc::new(HtmlRenderStore::open(dir.path().join("html")).expect("html renders"));

    let reject_error = Arc::new(Mutex::new(Some((
        false,
        "Model 'deepseek-flash' not found".to_string(),
    ))));

    let model_calls = Arc::new(Mutex::new(Vec::new()));

    let mut config = AppRuntimeConfig::new(db.clone(), blobs, html_renders);

    let reject_error_for_factory = Arc::clone(&reject_error);
    let model_calls_for_factory = Arc::clone(&model_calls);

    config.client_factory = Some(simple_client_factory(move |_tx| RejectingModelClient {
        reject_error: Arc::clone(&reject_error_for_factory),
        model_calls: Arc::clone(&model_calls_for_factory),
    }));

    let runtime = AppRuntime::start(config).await.expect("start runtime");

    let ws_id = WorkspaceId::from("ws-claude-model-err");
    let ws_dir = dir.path().join("repo");

    fs::create_dir_all(&ws_dir).expect("create repo dir");

    let ws_seed = WorkspaceConfig {
        id: ws_id.clone(),
        name: "Repo".to_string(),
        root_path: ws_dir.to_string_lossy().to_string(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        temporary: false,
        created_at_ms: 1,
        updated_at_ms: 1,
    };

    db.write(move |db| db.upsert_workspace(&ws_seed, Some(0)))
        .await
        .expect("insert workspace");

    let mut provider = ProviderConfig {
        id: ProviderId::from("claude-custom"),
        name: "Claude Custom".to_string(),
        icon: "claudecode".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: false,
        options: ProviderOptions::Claude(ClaudeProviderOptions {
            binary_path: "claude".to_string(),
            config_dir: String::new(),
            allow_bypass_permissions: true,
            extra_args: Vec::new(),
            debug_log: false,
            custom_api: None,
        }),
        env: Vec::new(),
        models: Some(ProviderModelSettings {
            custom_models: vec![CustomModelEntry {
                slug: "deepseek-flash".to_string(),
                name: Some("deepseek-flash".to_string()),
                options: None,
            }],
            ..ProviderModelSettings::default()
        }),
        prompt_cache_ttl: None,
        sort_order: 1,
    };

    let provider_seed = provider.clone();

    db.write(move |db| db.upsert_provider(&provider_seed, 1))
        .await
        .expect("save provider");

    let pending_map: Arc<Mutex<HashMap<ChatId, PendingChatOptions>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let template_cache: Arc<Mutex<HashMap<ProviderId, Vec<ChatConfigOption>>>> =
        Arc::new(Mutex::new(HashMap::new()));

    // 1. Queued custom model failure aborts startup instead of falling back to default.
    let chat_explicit = runtime
        .create_local_chat(
            &ws_id,
            &provider,
            ws_dir.to_string_lossy().to_string(),
            None,
        )
        .await
        .expect("create explicit chat");

    pending_map
        .lock()
        .entry(chat_explicit.chat_id.clone())
        .or_default()
        .set_config_option("model".to_string(), "deepseek-flash".to_string());

    let err = match start_or_reconnect_chat(
        &runtime,
        &db,
        &pending_map,
        &template_cache,
        &chat_explicit.chat_id,
        &ws_id,
        &provider,
        false,
    )
    .await
    {
        Ok(_) => panic!("explicit queued model failure must abort start_or_reconnect_chat"),
        Err(err) => err,
    };

    assert_eq!(err.message, "Model 'deepseek-flash' not found");
    assert!(!err.is_auth_required);
    assert!(
        !pending_map.lock().contains_key(&chat_explicit.chat_id),
        "failed pending model entry must be drained"
    );
    assert!(template_cache.lock().contains_key(&provider.id));
    assert_eq!(*model_calls.lock(), vec!["deepseek-flash".to_string()]);

    // 2. Explicit provider default_model failure on a fresh chat also aborts startup and preserves AuthRequired.
    *reject_error.lock() = Some((
        true,
        "Authentication failed. Please check your API credentials.".to_string(),
    ));

    model_calls.lock().clear();

    provider.models.as_mut().expect("models").default_model = Some("deepseek-flash".to_string());

    let provider_update = provider.clone();

    db.write(move |db| db.upsert_provider(&provider_update, 2))
        .await
        .expect("update provider default_model");

    let chat_default = runtime
        .create_local_chat(
            &ws_id,
            &provider,
            ws_dir.to_string_lossy().to_string(),
            None,
        )
        .await
        .expect("create default-model chat");

    let auth_err = match start_or_reconnect_chat(
        &runtime,
        &db,
        &pending_map,
        &template_cache,
        &chat_default.chat_id,
        &ws_id,
        &provider,
        false,
    )
    .await
    {
        Ok(_) => panic!("configured provider default_model failure must abort startup"),
        Err(err) => err,
    };

    assert!(auth_err.is_auth_required);
    assert_eq!(*model_calls.lock(), vec!["deepseek-flash".to_string()]);

    // 3. Stale historical saved_model on a resumed chat falls back gracefully without aborting.
    *reject_error.lock() = Some((false, "Model 'retired-model' not found".to_string()));

    model_calls.lock().clear();

    provider
        .models
        .as_mut()
        .expect("models")
        .custom_models
        .push(CustomModelEntry {
            slug: "retired-model".to_string(),
            name: None,
            options: None,
        });

    let chat_resumed = runtime
        .create_local_chat(
            &ws_id,
            &provider,
            ws_dir.to_string_lossy().to_string(),
            None,
        )
        .await
        .expect("create resumed chat");

    let resumed_chat_id = chat_resumed.chat_id.clone();

    db.write(move |db| {
        db.update_chat(
            &resumed_chat_id,
            &ChatRecordPatch {
                last_model_id: Some(Some("retired-model".to_string())),
                ..ChatRecordPatch::default()
            },
        )
    })
    .await
    .expect("persist stale saved model");

    let resumed_active = start_or_reconnect_chat(
        &runtime,
        &db,
        &pending_map,
        &template_cache,
        &chat_resumed.chat_id,
        &ws_id,
        &provider,
        false,
    )
    .await
    .expect("stale saved_model on resumed chat should fall back gracefully");

    assert!(resumed_active.is_live());
    assert_eq!(*model_calls.lock(), vec!["retired-model".to_string()]);
}

#[test]
fn open_at_creates_nmd_sqlite() {
    let fresh_dir = TempDir::new().expect("fresh dir");
    let fresh_bridge = RuntimeBridge::open_at(fresh_dir.path().to_path_buf()).expect("open");

    assert!(fresh_dir.path().join(DATABASE_FILE_NAME).is_file());

    drop(fresh_bridge);
}

#[test]
fn open_at_migrates_legacy_niumadev_sqlite() {
    let dir = TempDir::new().expect("legacy dir");
    let legacy_path = dir.path().join(LEGACY_DATABASE_FILE_NAME);

    {
        let (db, ()) = Database::open_and_hydrate(&legacy_path, |db| {
            db.upsert_workspace(
                &WorkspaceConfig {
                    id: WorkspaceId::from("ws-legacy"),
                    name: "Legacy Workspace".to_string(),
                    root_path: "/tmp/legacy-ws".to_string(),
                    additional_dirs: Vec::new(),
                    trust_policy: None,
                    default_provider_id: None,
                    temporary: false,
                    created_at_ms: 1,
                    updated_at_ms: 1,
                },
                Some(0),
            )
        })
        .expect("open legacy db");

        drop(db);
    }

    let bridge = RuntimeBridge::open_at(dir.path().to_path_buf()).expect("open migrated");

    assert!(dir.path().join(DATABASE_FILE_NAME).is_file());
    assert!(!legacy_path.exists());

    let state = bridge.hydrate_initial_state().expect("hydrate shell state");

    assert!(
        state
            .workspaces
            .iter()
            .any(|ws| ws.id == WorkspaceId::from("ws-legacy"))
    );
}

#[test]
fn open_at_keeps_existing_nmd_sqlite_when_legacy_also_exists() {
    let dir = TempDir::new().expect("both db dir");
    let legacy_path = dir.path().join(LEGACY_DATABASE_FILE_NAME);
    let current_path = dir.path().join(DATABASE_FILE_NAME);

    for (path, ws_id, name) in [
        (&legacy_path, "ws-legacy", "Legacy Workspace"),
        (&current_path, "ws-current", "Current Workspace"),
    ] {
        let ws_id = ws_id.to_string();
        let name = name.to_string();

        let (db, ()) = Database::open_and_hydrate(path, move |db| {
            db.upsert_workspace(
                &WorkspaceConfig {
                    id: WorkspaceId::from(ws_id.clone()),
                    name,
                    root_path: format!("/tmp/{ws_id}"),
                    additional_dirs: Vec::new(),
                    trust_policy: None,
                    default_provider_id: None,
                    temporary: false,
                    created_at_ms: 1,
                    updated_at_ms: 1,
                },
                Some(0),
            )
        })
        .expect("open db");

        drop(db);
    }

    let bridge = RuntimeBridge::open_at(dir.path().to_path_buf()).expect("open existing");

    assert!(current_path.is_file());
    assert!(legacy_path.is_file());

    let state = bridge.hydrate_initial_state().expect("hydrate shell state");

    let ws_ids: Vec<String> = state
        .workspaces
        .iter()
        .map(|ws| ws.id.to_string())
        .collect();

    assert_eq!(ws_ids, vec!["ws-current"]);
}
