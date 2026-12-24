//! Unit and integration tests for `AppRuntime` startup option reconciliation and SQLite migration.

use nmd_base::FieldPatch;
use nmd_base::id::{BackgroundTaskId, ExternalChatId};
use nmd_chat::load_background_task_output_blocking;
use nmd_protocol::chat::{BackgroundTask, ConfigSelectOption};
use nmd_protocol::workspace::WorkspaceType;
use nmd_storage::provider::{
    AcpProviderOptions, AntigravityProviderOptions, ProviderModelSettings, ProviderOptions,
};
use nmd_storage::records::ChatRecordPatch;
use tempfile::TempDir;

use super::session_startup::*;
use super::*;

fn sample_antigravity_live_options() -> Vec<ChatConfigOption> {
    vec![
        ChatConfigOption::select(
            "mode",
            "Mode",
            "default",
            vec![
                ConfigSelectOption::new("default", "Default"),
                ConfigSelectOption::new("accept-edits", "Accept edits"),
                ConfigSelectOption::new("auto", "Auto"),
                ConfigSelectOption::new("plan", "Plan"),
            ],
        ),
        ChatConfigOption::select(
            "model",
            "Model",
            "gemini-4-neon",
            vec![
                ConfigSelectOption::new("gemini-4-neon", "Gemini 4 Neon"),
                ConfigSelectOption::new("claude-opus-5-5", "Claude Opus 5.5"),
            ],
        ),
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

    use nmd_protocol::chat::{BackgroundTaskStatus, BackgroundTaskType};

    let direct_task = BackgroundTask {
        task_id: BackgroundTaskId::from("conv-1/task-101"),
        group_id: "default".to_string(),
        turn: 1,
        task_type: BackgroundTaskType::Command,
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
    use nmd_chat::agent_client::{BoxFuture, ChatSessionStart, PromptOutcome, PromptSubmission};
    use nmd_chat::error::ChatError;
    use nmd_chat::test_support::{TestAgentClient, simple_client_factory};
    use nmd_storage::mcp::McpServerConfig;
    use nmd_storage::provider::{ClaudeProviderOptions, CustomModelEntry};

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
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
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
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            self.start_chat(cwd, additional_dirs, mcp_servers)
        }

        fn fork_chat(
            &self,
            _source_external_chat_id: ExternalChatId,
            cwd: String,
            additional_dirs: Vec<String>,
            mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            self.start_chat(cwd, additional_dirs, mcp_servers)
        }

        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            Box::pin(async {
                Err(ChatError::internal(
                    "send_prompt must not be invoked when startup model switch fails",
                ))
            })
        }

        fn set_config_option(
            &self,
            _external_chat_id: ExternalChatId,
            config_id: String,
            value: String,
        ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, ChatError>> {
            let reject_error = Arc::clone(&self.reject_error);
            let model_calls = Arc::clone(&self.model_calls);

            Box::pin(async move {
                if config_id.eq_ignore_ascii_case("model") {
                    model_calls.lock().push(value.clone());

                    if let Some((is_auth, msg)) = reject_error.lock().clone() {
                        return Err(if is_auth {
                            ChatError::auth_required(msg)
                        } else {
                            ChatError::internal(msg)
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

    let mut config = ChatRuntimeConfig::new(db.clone(), blobs, html_renders);

    let reject_error_for_factory = Arc::clone(&reject_error);
    let model_calls_for_factory = Arc::clone(&model_calls);

    config.client_factory = Some(simple_client_factory(move |_tx| RejectingModelClient {
        reject_error: Arc::clone(&reject_error_for_factory),
        model_calls: Arc::clone(&model_calls_for_factory),
    }));

    let runtime = ChatRuntime::start(config).await.expect("start runtime");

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
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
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

    let template_cache: Arc<ProviderOptionTemplateCache> = Arc::new(Mutex::new(HashMap::new()));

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
                last_model_id: FieldPatch::Set("retired-model".to_string()),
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

#[tokio::test]
async fn startup_preserves_prestart_thought_level_when_provider_has_default_model() {
    use nmd_chat::agent_client::{
        BoxFuture, ChatSessionStart, PromptOutcome, PromptStopReason, PromptSubmission,
    };
    use nmd_chat::error::ChatError;
    use nmd_chat::test_support::{TestAgentClient, simple_client_factory};
    use nmd_storage::mcp::McpServerConfig;
    use nmd_storage::provider::CodexProviderOptions;

    struct CodexStartupClient {
        boot_model: String,
        boot_effort: String,
        current_model: Arc<Mutex<String>>,
        current_effort: Arc<Mutex<String>>,
        config_calls: Arc<Mutex<Vec<(String, String)>>>,
    }

    impl CodexStartupClient {
        fn build_options(&self) -> Vec<ChatConfigOption> {
            vec![
                ChatConfigOption::select(
                    "mode",
                    "Mode",
                    "auto",
                    vec![
                        ConfigSelectOption::new("auto", "Auto"),
                        ConfigSelectOption::new("plan", "Plan"),
                    ],
                ),
                ChatConfigOption::select(
                    "model",
                    "Model",
                    self.current_model.lock().clone(),
                    vec![
                        ConfigSelectOption::new("gpt-5.3-codex", "GPT-5.3 Codex"),
                        ConfigSelectOption::new("gpt-5.4", "GPT-5.4"),
                    ],
                ),
                ChatConfigOption::select(
                    "thought_level",
                    "Reasoning",
                    self.current_effort.lock().clone(),
                    vec![
                        ConfigSelectOption::new("low", "Low"),
                        ConfigSelectOption::new("medium", "Medium"),
                        ConfigSelectOption::new("high", "High"),
                        ConfigSelectOption::new("xhigh", "Extra High"),
                    ],
                ),
            ]
        }
    }

    impl TestAgentClient for CodexStartupClient {
        fn start_chat(
            &self,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            *self.current_model.lock() = self.boot_model.clone();
            *self.current_effort.lock() = self.boot_effort.clone();

            let options = self.build_options();

            Box::pin(async move {
                Ok(ChatSessionStart {
                    external_chat_id: ExternalChatId::from("thread-codex-1"),
                    config_options: options,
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
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            self.start_chat(cwd, additional_dirs, mcp_servers)
        }

        fn fork_chat(
            &self,
            _source_external_chat_id: ExternalChatId,
            cwd: String,
            additional_dirs: Vec<String>,
            mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            self.start_chat(cwd, additional_dirs, mcp_servers)
        }

        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            Box::pin(async {
                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }

        fn set_config_option(
            &self,
            _external_chat_id: ExternalChatId,
            config_id: String,
            value: String,
        ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, ChatError>> {
            self.config_calls
                .lock()
                .push((config_id.clone(), value.clone()));

            if config_id == "model" {
                *self.current_model.lock() = value;
            } else if config_id == "thought_level" {
                *self.current_effort.lock() = value;
            }

            let options = self.build_options();

            Box::pin(async move { Ok(options) })
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let db = Database::open_in_memory().expect("db");
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));

    let html_renders =
        Arc::new(HtmlRenderStore::open(dir.path().join("html")).expect("html renders"));

    let boot_model = Arc::new(Mutex::new("gpt-5.3-codex".to_string()));
    let boot_effort = Arc::new(Mutex::new("medium".to_string()));
    let config_calls = Arc::new(Mutex::new(Vec::new()));

    let mut config = ChatRuntimeConfig::new(db.clone(), blobs, html_renders);

    let boot_model_for_factory = Arc::clone(&boot_model);
    let boot_effort_for_factory = Arc::clone(&boot_effort);
    let config_calls_for_factory = Arc::clone(&config_calls);

    config.client_factory = Some(simple_client_factory(move |_tx| {
        let bm = boot_model_for_factory.lock().clone();
        let be = boot_effort_for_factory.lock().clone();

        CodexStartupClient {
            boot_model: bm.clone(),
            boot_effort: be.clone(),
            current_model: Arc::new(Mutex::new(bm)),
            current_effort: Arc::new(Mutex::new(be)),
            config_calls: Arc::clone(&config_calls_for_factory),
        }
    }));

    let runtime = ChatRuntime::start(config).await.expect("start runtime");

    let ws_id = WorkspaceId::from("ws-codex-effort");
    let ws_dir = dir.path().join("repo");

    fs::create_dir_all(&ws_dir).expect("create repo dir");

    let ws_seed = WorkspaceConfig {
        id: ws_id.clone(),
        name: "Repo".to_string(),
        root_path: ws_dir.to_string_lossy().to_string(),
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

    db.write(move |db| db.upsert_workspace(&ws_seed, Some(0)))
        .await
        .expect("insert workspace");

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
            extra_args: Vec::new(),
            debug_log: false,
            custom_api: None,
        }),
        env: Vec::new(),
        models: Some(ProviderModelSettings {
            default_model: Some("gpt-5.4".to_string()),
            default_thought_level: Some("high".to_string()),
            ..ProviderModelSettings::default()
        }),
        prompt_cache_ttl: None,
        sort_order: 2,
    };

    let provider_seed = provider.clone();

    db.write(move |db| db.upsert_provider(&provider_seed, 1))
        .await
        .expect("save codex provider");

    let pending_map: Arc<Mutex<HashMap<ChatId, PendingChatOptions>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let template_cache: Arc<ProviderOptionTemplateCache> = Arc::new(Mutex::new(HashMap::new()));

    // 1. User switches thought_level before start without switching model, while provider configures
    //    default_model + default_thought_level and backend boots on a different model/effort.
    let chat_a = runtime
        .create_local_chat(
            &ws_id,
            &provider,
            ws_dir.to_string_lossy().to_string(),
            None,
        )
        .await
        .expect("create chat_a");

    pending_map
        .lock()
        .entry(chat_a.chat_id.clone())
        .or_default()
        .set_config_option("thought_level".to_string(), "xhigh".to_string());

    let active_a = start_or_reconnect_chat(
        &runtime,
        &db,
        &pending_map,
        &template_cache,
        &chat_a.chat_id,
        &ws_id,
        &provider,
        false,
    )
    .await
    .expect("start chat_a");

    assert_eq!(
        *config_calls.lock(),
        vec![
            ("model".to_string(), "gpt-5.4".to_string()),
            ("thought_level".to_string(), "xhigh".to_string()),
        ],
        "startup default model reconciliation must keep explicit pre-start thought_level"
    );

    let opts_a = active_a.config_options();

    assert_eq!(
        find_config_option_value(&opts_a, "model").as_deref(),
        Some("gpt-5.4")
    );
    assert_eq!(
        find_config_option_value(&opts_a, "thought_level").as_deref(),
        Some("xhigh")
    );

    // 2. Backend boots already on default_model ("gpt-5.4") with native effort "medium"; user
    //    switches pre-start effort from configured default "high" to "medium".
    *boot_model.lock() = "gpt-5.4".to_string();
    *boot_effort.lock() = "medium".to_string();

    config_calls.lock().clear();

    let chat_b = runtime
        .create_local_chat(
            &ws_id,
            &provider,
            ws_dir.to_string_lossy().to_string(),
            None,
        )
        .await
        .expect("create chat_b");

    pending_map
        .lock()
        .entry(chat_b.chat_id.clone())
        .or_default()
        .set_config_option("thought_level".to_string(), "medium".to_string());

    let active_b = start_or_reconnect_chat(
        &runtime,
        &db,
        &pending_map,
        &template_cache,
        &chat_b.chat_id,
        &ws_id,
        &provider,
        false,
    )
    .await
    .expect("start chat_b");

    assert!(
        config_calls.lock().is_empty(),
        "already matching model and explicit thought_level must not emit redundant RPCs or revert to provider default"
    );
    assert_eq!(
        find_config_option_value(&active_b.config_options(), "thought_level").as_deref(),
        Some("medium")
    );

    let chat_b_id = chat_b.chat_id.clone();

    let persisted_b = db
        .read(move |db| db.get_chat(&chat_b_id))
        .await
        .expect("read chat_b")
        .expect("chat_b record");

    assert_eq!(
        persisted_b.last_thought_level.as_deref(),
        Some("medium"),
        "matched pre-start explicit thought_level must persist for later resume"
    );

    // 3. Fresh chat without pre-start thought_level still applies configured default_thought_level.
    config_calls.lock().clear();

    let chat_c = runtime
        .create_local_chat(
            &ws_id,
            &provider,
            ws_dir.to_string_lossy().to_string(),
            None,
        )
        .await
        .expect("create chat_c");

    let active_c = start_or_reconnect_chat(
        &runtime,
        &db,
        &pending_map,
        &template_cache,
        &chat_c.chat_id,
        &ws_id,
        &provider,
        false,
    )
    .await
    .expect("start chat_c");

    assert_eq!(
        *config_calls.lock(),
        vec![("thought_level".to_string(), "high".to_string())]
    );
    assert_eq!(
        find_config_option_value(&active_c.config_options(), "thought_level").as_deref(),
        Some("high")
    );
}

#[tokio::test]
async fn startup_forces_claude_placeholder_effort_sync_and_preserves_custom_acp_thought_id() {
    use nmd_chat::agent_client::{
        BoxFuture, ChatSessionStart, PromptOutcome, PromptStopReason, PromptSubmission,
    };
    use nmd_chat::error::ChatError;
    use nmd_chat::test_support::{TestAgentClient, simple_client_factory};
    use nmd_protocol::chat::{ChatConfigOptionCategory, ChatConfigOptionType};
    use nmd_storage::mcp::McpServerConfig;
    use nmd_storage::provider::ClaudeProviderOptions;

    struct StartupOptionsClient {
        initial_options: Vec<ChatConfigOption>,
        options: Arc<Mutex<Vec<ChatConfigOption>>>,
        config_calls: Arc<Mutex<Vec<(String, String)>>>,
    }

    impl TestAgentClient for StartupOptionsClient {
        fn start_chat(
            &self,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            *self.options.lock() = self.initial_options.clone();

            let options = self.initial_options.clone();

            Box::pin(async move {
                Ok(ChatSessionStart {
                    external_chat_id: ExternalChatId::from("ext-session-1"),
                    config_options: options,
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
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            self.start_chat(cwd, additional_dirs, mcp_servers)
        }

        fn fork_chat(
            &self,
            _source_external_chat_id: ExternalChatId,
            cwd: String,
            additional_dirs: Vec<String>,
            mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            self.start_chat(cwd, additional_dirs, mcp_servers)
        }

        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            Box::pin(async {
                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }

        fn set_config_option(
            &self,
            _external_chat_id: ExternalChatId,
            config_id: String,
            value: String,
        ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, ChatError>> {
            self.config_calls
                .lock()
                .push((config_id.clone(), value.clone()));

            let snapshot = {
                let mut guard = self.options.lock();

                for opt in guard.iter_mut() {
                    if opt.id.eq_ignore_ascii_case(&config_id) {
                        opt.current_value = value.clone();
                    }
                }

                guard.clone()
            };

            Box::pin(async move { Ok(snapshot) })
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let db = Database::open_in_memory().expect("db");
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));

    let html_renders =
        Arc::new(HtmlRenderStore::open(dir.path().join("html")).expect("html renders"));

    let next_initial_options: Arc<Mutex<Vec<ChatConfigOption>>> = Arc::new(Mutex::new(Vec::new()));
    let config_calls = Arc::new(Mutex::new(Vec::new()));

    let mut config = ChatRuntimeConfig::new(db.clone(), blobs, html_renders);

    let init_opts_for_factory = Arc::clone(&next_initial_options);
    let config_calls_for_factory = Arc::clone(&config_calls);

    config.client_factory = Some(simple_client_factory(move |_tx| {
        let initial = init_opts_for_factory.lock().clone();

        StartupOptionsClient {
            initial_options: initial.clone(),
            options: Arc::new(Mutex::new(initial)),
            config_calls: Arc::clone(&config_calls_for_factory),
        }
    }));

    let runtime = ChatRuntime::start(config).await.expect("start runtime");

    let ws_id = WorkspaceId::from("ws-claude-acp-effort");
    let ws_dir = dir.path().join("repo");

    fs::create_dir_all(&ws_dir).expect("create repo dir");

    let ws_seed = WorkspaceConfig {
        id: ws_id.clone(),
        name: "Repo".to_string(),
        root_path: ws_dir.to_string_lossy().to_string(),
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

    db.write(move |db| db.upsert_workspace(&ws_seed, Some(0)))
        .await
        .expect("insert workspace");

    let claude = ProviderConfig {
        id: ProviderId::from("claude"),
        name: "Claude Code".to_string(),
        icon: "claudecode".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: true,
        options: ProviderOptions::Claude(ClaudeProviderOptions {
            binary_path: String::new(),
            config_dir: String::new(),
            allow_bypass_permissions: true,
            extra_args: Vec::new(),
            debug_log: false,
            custom_api: None,
        }),
        env: Vec::new(),
        models: Some(ProviderModelSettings {
            default_model: Some("claude-sonnet-4-6".to_string()),
            default_thought_level: Some("high".to_string()),
            ..ProviderModelSettings::default()
        }),
        prompt_cache_ttl: None,
        sort_order: 1,
    };

    let claude_seed = claude.clone();

    db.write(move |db| db.upsert_provider(&claude_seed, 1))
        .await
        .expect("save claude provider");

    let pending_map: Arc<Mutex<HashMap<ChatId, PendingChatOptions>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let template_cache: Arc<ProviderOptionTemplateCache> = Arc::new(Mutex::new(HashMap::new()));

    // 1. Claude synthesizes "high" before system/init; explicit pre-start "high" must STILL push
    //    set_config_option("thought_level", "high") so CLI settings (e.g. "medium") don't win.
    *next_initial_options.lock() = vec![
        ChatConfigOption::select(
            "mode",
            "Mode",
            "auto",
            vec![ConfigSelectOption::new("auto", "Auto")],
        ),
        ChatConfigOption::select(
            "model",
            "Model",
            "claude-sonnet-4-6",
            vec![ConfigSelectOption::new(
                "claude-sonnet-4-6",
                "Claude Sonnet 4.6",
            )],
        ),
        ChatConfigOption::select(
            "thought_level",
            "Effort",
            "high",
            vec![
                ConfigSelectOption::new("low", "Low"),
                ConfigSelectOption::new("medium", "Medium"),
                ConfigSelectOption::new("high", "High"),
            ],
        ),
    ];

    let claude_chat_explicit = runtime
        .create_local_chat(&ws_id, &claude, ws_dir.to_string_lossy().to_string(), None)
        .await
        .expect("create claude explicit chat");

    pending_map
        .lock()
        .entry(claude_chat_explicit.chat_id.clone())
        .or_default()
        .set_config_option("thought_level".to_string(), "high".to_string());

    let _ = start_or_reconnect_chat(
        &runtime,
        &db,
        &pending_map,
        &template_cache,
        &claude_chat_explicit.chat_id,
        &ws_id,
        &claude,
        false,
    )
    .await
    .expect("start claude explicit chat");

    assert_eq!(
        *config_calls.lock(),
        vec![("thought_level".to_string(), "high".to_string())],
        "Claude must still dispatch explicit pre-start 'high' instead of trusting placeholder match"
    );

    // 2. Claude with configured default_thought_level="high" and no pre-start override must also
    //    push "high" on startup.
    config_calls.lock().clear();

    let claude_chat_default = runtime
        .create_local_chat(&ws_id, &claude, ws_dir.to_string_lossy().to_string(), None)
        .await
        .expect("create claude default chat");

    let _ = start_or_reconnect_chat(
        &runtime,
        &db,
        &pending_map,
        &template_cache,
        &claude_chat_default.chat_id,
        &ws_id,
        &claude,
        false,
    )
    .await
    .expect("start claude default chat");

    assert_eq!(
        *config_calls.lock(),
        vec![("thought_level".to_string(), "high".to_string())],
        "Claude configured default_thought_level='high' must be pushed on startup"
    );

    // 3. Generic ACP server exposing a custom thought-level ID ("thinking_level") with category
    //    "thought_level": pre-start selection must NOT be reverted to default_thought_level.
    let acp = ProviderConfig {
        id: ProviderId::from("custom-acp"),
        name: "Custom ACP".to_string(),
        icon: "acp".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: false,
        options: ProviderOptions::Acp(AcpProviderOptions {
            preset: Some("custom".to_string()),
            command: "custom-acp".to_string(),
            args: Vec::new(),
            debug_log: false,
            custom_api: None,
        }),
        env: Vec::new(),
        models: Some(ProviderModelSettings {
            default_model: Some("acp-model-2".to_string()),
            default_thought_level: Some("high".to_string()),
            ..ProviderModelSettings::default()
        }),
        prompt_cache_ttl: None,
        sort_order: 5,
    };

    let acp_seed = acp.clone();

    db.write(move |db| db.upsert_provider(&acp_seed, 2))
        .await
        .expect("save custom acp provider");

    *next_initial_options.lock() = vec![
        ChatConfigOption::select(
            "mode",
            "Mode",
            "default",
            vec![ConfigSelectOption::new("default", "Default")],
        ),
        ChatConfigOption::select(
            "model",
            "Model",
            "acp-model-1",
            vec![
                ConfigSelectOption::new("acp-model-1", "ACP Model 1"),
                ConfigSelectOption::new("acp-model-2", "ACP Model 2"),
            ],
        ),
        ChatConfigOption {
            id: "thinking_level".to_string(),
            name: "Thinking".to_string(),
            option_category: ChatConfigOptionCategory::ThoughtLevel,
            category: Some("thought_level".to_string()),
            description: None,
            option_type: ChatConfigOptionType::Select,
            current_value: "medium".to_string(),
            options: vec![
                ConfigSelectOption::new("low", "Low"),
                ConfigSelectOption::new("medium", "Medium"),
                ConfigSelectOption::new("high", "High"),
            ],
        },
    ];

    config_calls.lock().clear();

    let acp_chat = runtime
        .create_local_chat(&ws_id, &acp, ws_dir.to_string_lossy().to_string(), None)
        .await
        .expect("create acp chat");

    pending_map
        .lock()
        .entry(acp_chat.chat_id.clone())
        .or_default()
        .set_config_option("thinking_level".to_string(), "low".to_string());

    let active_acp = start_or_reconnect_chat(
        &runtime,
        &db,
        &pending_map,
        &template_cache,
        &acp_chat.chat_id,
        &ws_id,
        &acp,
        false,
    )
    .await
    .expect("start custom acp chat");

    assert_eq!(
        *config_calls.lock(),
        vec![
            ("model".to_string(), "acp-model-2".to_string()),
            ("thinking_level".to_string(), "low".to_string()),
        ],
        "custom ACP thought-level option ID must be recognized as explicit and not reverted to default"
    );
    assert_eq!(
        find_config_option_value(&active_acp.config_options(), "thinking_level").as_deref(),
        Some("low")
    );
}

#[test]
fn open_at_creates_nmd_sqlite() {
    let fresh_dir = TempDir::new().expect("fresh dir");
    let fresh_bridge = AppRuntime::open_at(fresh_dir.path().to_path_buf()).expect("open");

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
                    workspace_type: WorkspaceType::Standard,
                    bot_id: None,
                    temporary: false,
                    pinned: false,
                    created_at_ms: 1,
                    updated_at_ms: 1,
                },
                Some(0),
            )
        })
        .expect("open legacy db");

        drop(db);
    }

    let bridge = AppRuntime::open_at(dir.path().to_path_buf()).expect("open migrated");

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
                    workspace_type: WorkspaceType::Standard,
                    bot_id: None,
                    temporary: false,
                    pinned: false,
                    created_at_ms: 1,
                    updated_at_ms: 1,
                },
                Some(0),
            )
        })
        .expect("open db");

        drop(db);
    }

    let bridge = AppRuntime::open_at(dir.path().to_path_buf()).expect("open existing");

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

#[test]
fn local_image_reader_rejects_unc_paths_and_records_file_stamp() {
    let unc_err = read_local_image_file(Path::new(r"\\server\share\pic.png"))
        .expect_err("UNC path must be rejected");

    assert!(unc_err.contains("not allowed"));

    let dir = TempDir::new().expect("temp dir");
    let img_path = dir.path().join("sample.png");

    let tiny_png: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8,
        0xCF, 0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89, 0x99, 0x3D, 0x1D, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    fs::write(&img_path, tiny_png).expect("write png");

    let loaded = read_local_image_file(&img_path).expect("read local png");

    assert_eq!(loaded.bytes, tiny_png);
    assert_eq!(loaded.media_type.as_deref(), Some("image/png"));
    assert_eq!(
        loaded.file_stamp.map(|s| s.len),
        Some(tiny_png.len() as u64)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_image_fetcher_loads_png_and_rejects_non_image_or_bad_scheme() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8,
        0xCF, 0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89, 0x99, 0x3D, 0x1D, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");

    let addr = listener.local_addr().expect("local addr");

    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };

            let mut req_buf = [0u8; 1024];

            let n = socket.read(&mut req_buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&req_buf[..n]);

            if req.starts_with("GET /ok.png ") {
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    TINY_PNG.len()
                );

                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(TINY_PNG).await;
            } else {
                let body = b"<html>not an image</html>";

                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );

                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(body).await;
            }
        }
    });

    let client = build_remote_image_http_client();
    let handle = TokioHandle::current();

    assert!(
        fetch_remote_image_bytes("ftp://example.com/a.png", &client, &handle).is_err(),
        "non-http(s) scheme must be rejected"
    );

    let ok_url = format!("http://{addr}/ok.png");
    let loaded = fetch_remote_image_bytes(&ok_url, &client, &handle).expect("fetch png");

    assert_eq!(loaded.bytes, TINY_PNG);
    assert_eq!(loaded.media_type.as_deref(), Some("image/png"));

    let html_url = format!("http://{addr}/page.html");

    let err = fetch_remote_image_bytes(&html_url, &client, &handle)
        .expect_err("HTML payload must be rejected");

    assert!(err.contains("supported image"));

    let _ = server.await;
}

#[gpui::test]
async fn foreground_runtime_chat_ops_execute_on_tokio_without_main_thread_runtime(
    cx: &mut gpui::TestAppContext,
) {
    use nmd_base::id::TranscriptItemId;
    use nmd_protocol::chat::{AssistantMessageItem, ChatBackendMeta, UserMessageItem};
    use nmd_protocol::workspace::ChatLifecycle;
    use nmd_storage::records::{ChatRecord, WorkspaceConfig};

    cx.background_executor.allow_parking();
    cx.update(gpui_tokio::init);

    assert!(
        TokioHandle::try_current().is_err(),
        "test must run on the GPUI foreground thread outside any Tokio runtime context"
    );

    let temp = TempDir::new().expect("temp dir");
    let runtime = AppRuntime::open_in_memory(temp.path()).expect("open in-memory runtime");
    let hydrated = runtime.hydrate_initial_state().expect("hydrate initial");

    let provider = hydrated
        .providers
        .into_iter()
        .next()
        .expect("default builtin provider");

    let ws = WorkspaceConfig {
        id: WorkspaceId::from("ws-fg-offload"),
        name: "Offload WS".to_string(),
        root_path: temp.path().to_string_lossy().into_owned(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        pinned: false,
        temporary: false,
        default_provider_id: None,
        created_at_ms: 1_000,
        updated_at_ms: 1_000,
    };

    runtime.upsert_workspace(&ws);

    let chat_id = ChatId::from("chat-fg-offload-cold");

    let chat = ChatRecord {
        chat_id: chat_id.clone(),
        workspace_id: ws.id.clone(),
        provider_id: Some(provider.id.clone()),
        provider_type: provider.ty(),
        external_chat_id: ExternalChatId::from("local-chat-fg-offload-cold"),
        cwd: ws.root_path.clone(),
        title: "Cold Offload Chat".to_string(),
        custom_title: None,
        lifecycle: ChatLifecycle::Open,
        hibernated: false,
        pinned: false,
        chat_type: ChatType::Main,
        parent_chat_id: None,
        forked_from_turn: None,
        forked_from_item_id: None,
        pending_handoff_text: None,
        tab_order: 1_000,
        last_mode_id: None,
        last_model_id: None,
        last_thought_level: None,
        usage: None,
        plan: Vec::new(),
        backend_meta: ChatBackendMeta::default(),
        created_at_ms: 1_000,
        updated_at_ms: 1_000,
        last_activity_at_ms: None,
        archived_at_ms: None,
    };

    let chat_for_db = chat.clone();

    runtime
        .db_for_test()
        .write(move |db| db.upsert_chat(&chat_for_db))
        .await
        .expect("persist chat record");

    let chat_id_seed = chat.chat_id.clone();

    runtime
        .db_for_test()
        .write(move |db| {
            db.replace_transcript(
                &chat_id_seed,
                &[
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("u1"),
                        turn: 1,
                        text: "Check Tokio offload".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 1_100,
                    })),
                    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                        id: TranscriptItemId::from("a1"),
                        turn: 1,
                        text: "Offloaded cleanly".to_string(),
                        streaming: false,
                        images: None,
                        async_questions: None,
                        created_at_ms: 1_200,
                    })),
                ],
            )
        })
        .await
        .expect("seed transcript");

    let attached = cx
        .update(|cx| runtime.attach_chat(&chat.chat_id, DEFAULT_HISTORY_TAIL_SIZE, cx))
        .await
        .expect("attach_chat on Tokio");

    match attached {
        AttachedChat::Live {
            prepared_snapshot, ..
        } => assert_eq!(prepared_snapshot.snapshot().items.len(), 2),
    }

    let outline = cx
        .update(|cx| runtime.outline(&chat.chat_id, cx))
        .await
        .expect("outline on Tokio");

    assert_eq!(outline.entries.len(), 1);

    let full = cx
        .update(|cx| runtime.load_full_transcript(&chat.chat_id, cx))
        .await
        .expect("load_full_transcript on Tokio");

    assert_eq!(full.len(), 2);

    let prompts = cx
        .update(|cx| runtime.load_recent_user_prompts(&chat.chat_id, 10, cx))
        .await
        .expect("load_recent_user_prompts on Tokio");

    assert_eq!(prompts, vec!["Check Tokio offload".to_string()]);

    let forked = cx
        .update(|cx| runtime.fork_local_chat(&chat.chat_id, Some("Forked".to_string()), None, cx))
        .await
        .expect("fork_local_chat on Tokio");

    assert_ne!(forked.chat_id, chat.chat_id);

    let side = cx
        .update(|cx| runtime.create_side_chat(&chat.chat_id, Some("Side".to_string()), cx))
        .await
        .expect("create_side_chat on Tokio");

    assert_eq!(side.parent_chat_id.as_ref(), Some(&chat.chat_id));

    let promoted = cx
        .update(|cx| runtime.promote_side_chat(&side.chat_id, cx))
        .await
        .expect("promote_side_chat on Tokio");

    assert!(promoted.is_some());
}

#[gpui::test]
async fn desktop_queue_ops_map_not_found_and_validation_errors(cx: &mut gpui::TestAppContext) {
    use std::sync::atomic::Ordering;

    use nmd_base::id::BlobId;
    use nmd_protocol::chat::{BlobRef, FileReference, FileReferenceType};
    use nmd_storage::records::WorkspaceConfig;
    use tokio::sync::oneshot;

    cx.background_executor.allow_parking();
    cx.update(gpui_tokio::init);

    let temp = TempDir::new().expect("temp dir");
    let runtime = AppRuntime::open_in_memory(temp.path()).expect("open runtime");
    let hydrated = runtime.hydrate_initial_state().expect("hydrate");
    let provider = hydrated.providers.into_iter().next().expect("provider");

    let ws = WorkspaceConfig {
        id: WorkspaceId::from("ws-desk-q"),
        name: "Desk Q".into(),
        root_path: temp.path().to_string_lossy().into_owned(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        pinned: false,
        temporary: false,
        default_provider_id: None,
        created_at_ms: 1,
        updated_at_ms: 1,
    };

    runtime.upsert_workspace(&ws);

    let missing_chat = ChatId::from("chat-missing-queue");

    // 1. Before runtime services are ready (chat_runtime() == None), update swallows to Ok(false)
    //    while steer surfaces "Chat is not running".
    let (not_ready_upd_tx, not_ready_upd_rx) = oneshot::channel();
    let (not_ready_steer_tx, not_ready_steer_rx) = oneshot::channel();

    cx.update(|cx| {
        runtime.update_queued_prompt(
            missing_chat.clone(),
            "item-1".into(),
            "text".into(),
            Vec::new(),
            Vec::new(),
            cx,
            move |res, _| {
                let _ = not_ready_upd_tx.send(res);
            },
        );

        runtime.steer_queued_prompt(missing_chat.clone(), "item-1".into(), cx, move |res, _| {
            let _ = not_ready_steer_tx.send(res);
        });
    });

    cx.run_until_parked();

    assert_eq!(not_ready_upd_rx.await.unwrap(), Ok(false));
    assert_eq!(
        not_ready_steer_rx.await.unwrap(),
        Err("Chat is not running".to_string())
    );

    // Enable chat_runtime() so subsequent calls exercise ChatRuntime error mapping.
    runtime
        .inner
        .runtime_services_ready
        .store(true, Ordering::Release);

    // 2. Desktop swallows NotFound -> Ok(false) / Ok(()) on update/edit/resume, but NOT on steer.
    let (upd_tx, upd_rx) = oneshot::channel();
    let (edit_tx, edit_rx) = oneshot::channel();
    let (res_tx, res_rx) = oneshot::channel();
    let (steer_tx, steer_rx) = oneshot::channel();

    cx.update(|cx| {
        runtime.update_queued_prompt(
            missing_chat.clone(),
            "item-1".into(),
            "text".into(),
            vec![BlobRef {
                blob_id: BlobId::from("b1"),
                media_type: "image/png".into(),
                byte_length: 4,
            }],
            vec![FileReference {
                relative_path: "a.rs".into(),
                absolute_path: format!("{}/a.rs", ws.root_path),
                reference_type: FileReferenceType::File,
            }],
            cx,
            move |res, _| {
                let _ = upd_tx.send(res);
            },
        );

        runtime.set_queued_prompt_editing(
            missing_chat.clone(),
            "item-1".into(),
            true,
            cx,
            move |res, _| {
                let _ = edit_tx.send(res);
            },
        );

        runtime.resume_queue(missing_chat.clone(), cx, move |res, _| {
            let _ = res_tx.send(res);
        });

        runtime.steer_queued_prompt(missing_chat.clone(), "item-1".into(), cx, move |res, _| {
            let _ = steer_tx.send(res);
        });
    });

    cx.run_until_parked();

    assert_eq!(upd_rx.await.unwrap(), Ok(false));
    assert_eq!(edit_rx.await.unwrap(), Ok(false));
    assert_eq!(res_rx.await.unwrap(), Ok(()));
    assert!(steer_rx.await.unwrap().is_err());

    // 3. Attached chat: InvalidRequest (empty update) surfaces as Err, missing item returns Ok(false).
    let chat = runtime.create_local_chat(&ws.id, &provider, ws.root_path.clone(), None);
    let chat_for_db = chat.clone();

    runtime
        .db_for_test()
        .write(move |db| db.upsert_chat(&chat_for_db))
        .await
        .expect("persist chat");

    let _ = cx
        .update(|cx| runtime.attach_chat(&chat.chat_id, DEFAULT_HISTORY_TAIL_SIZE, cx))
        .await
        .expect("attach");

    let (empty_tx, empty_rx) = oneshot::channel();
    let (miss_tx, miss_rx) = oneshot::channel();

    cx.update(|cx| {
        runtime.update_queued_prompt(
            chat.chat_id.clone(),
            "item-1".into(),
            "   ".into(),
            Vec::new(),
            Vec::new(),
            cx,
            move |res, _| {
                let _ = empty_tx.send(res);
            },
        );

        runtime.update_queued_prompt(
            chat.chat_id.clone(),
            "item-missing".into(),
            "valid".into(),
            Vec::new(),
            Vec::new(),
            cx,
            move |res, _| {
                let _ = miss_tx.send(res);
            },
        );
    });

    cx.run_until_parked();

    assert!(empty_rx.await.unwrap().is_err());
    assert_eq!(miss_rx.await.unwrap(), Ok(false));
}

#[test]
fn provider_option_template_cache_reuses_arc_on_equal_options_and_replaces_on_change() {
    let cache: ProviderOptionTemplateCache = Mutex::new(HashMap::new());
    let provider_id = ProviderId::from("antigravity");
    let options = sample_antigravity_live_options();

    store_provider_option_template(&cache, &provider_id, &options);

    let first = cache.lock().get(&provider_id).cloned().unwrap();

    // Identical options keep the existing Arc allocation untouched.
    store_provider_option_template(&cache, &provider_id, &options);

    let second = cache.lock().get(&provider_id).cloned().unwrap();

    assert!(Arc::ptr_eq(&first, &second));

    // Empty slices never overwrite a populated template.
    store_provider_option_template(&cache, &provider_id, &[]);

    let after_empty = cache.lock().get(&provider_id).cloned().unwrap();

    assert!(Arc::ptr_eq(&first, &after_empty));

    // Modified options swap in a new Arc slice.
    let mut changed = options;

    changed[0].current_value = "auto".to_string();

    store_provider_option_template_owned(&cache, &provider_id, changed);

    let third = cache.lock().get(&provider_id).cloned().unwrap();

    assert!(!Arc::ptr_eq(&first, &third));
    assert_eq!(third[0].current_value, "auto");
}
