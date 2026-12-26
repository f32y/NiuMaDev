//! Unit and integration tests for `AppRuntime` startup option reconciliation and SQLite migration.

use gpui::TestAppContext;
use nmd_base::FieldPatch;
use nmd_base::id::{BackgroundTaskId, BlobId, TranscriptItemId};
use nmd_chat::active_chat::ActiveChat;
use nmd_chat::agent_client::SharedAgentClient;
use nmd_chat::error::ChatError;
use nmd_chat::load_background_task_output_blocking;
use nmd_chat::runtime::new_local_chat_record;
use nmd_chat::test_support::{
    ScriptedAgentClient, ScriptedAgentFactoryExt, TurnScript, fn_client_factory,
};
use nmd_protocol::chat::{
    AssistantMessageItem, BackgroundTask, BackgroundTaskStatus, BackgroundTaskType, BlobRef,
    ChatConfigOptionCategory, ChatConfigOptionType, ConfigSelectOption, FileReference,
    FileReferenceType, UserMessageItem,
};
use nmd_protocol::fixtures::TINY_PNG;
use nmd_protocol::workspace::WorkspaceType;
use nmd_storage::provider::{
    AcpProviderOptions, AntigravityProviderOptions, ClaudeProviderOptions, CodexProviderOptions,
    CustomModelEntry, ProviderModelSettings, ProviderOptions,
};
use nmd_storage::records::ChatRecordPatch;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use super::media_loader::*;
use super::session_startup::*;
use super::*;

fn test_workspace(id: &str, name: &str, root_path: impl Into<String>) -> WorkspaceConfig {
    WorkspaceConfig {
        id: WorkspaceId::from(id),
        name: name.to_string(),
        root_path: root_path.into(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1,
        updated_at_ms: 1,
    }
}

fn test_provider(
    id: &str,
    name: &str,
    icon: &str,
    is_builtin: bool,
    options: ProviderOptions,
    models: Option<ProviderModelSettings>,
    sort_order: u32,
) -> ProviderConfig {
    ProviderConfig {
        id: ProviderId::from(id),
        name: name.to_string(),
        icon: icon.to_string(),
        accent_color: None,
        enabled: true,
        is_builtin,
        options,
        env: Vec::new(),
        models,
        prompt_cache_ttl: None,
        sort_order,
    }
}

fn select_opt(id: &str, name: &str, current: &str, choices: &[(&str, &str)]) -> ChatConfigOption {
    ChatConfigOption::select(
        id,
        name,
        current,
        choices
            .iter()
            .map(|(v, l)| ConfigSelectOption::new(*v, *l))
            .collect(),
    )
}

fn claude_options(binary_path: &str) -> ProviderOptions {
    ProviderOptions::Claude(ClaudeProviderOptions {
        binary_path: binary_path.to_string(),
        config_dir: String::new(),
        allow_bypass_permissions: true,
        extra_args: Vec::new(),
        debug_log: false,
        custom_api: None,
    })
}

fn codex_options() -> ProviderOptions {
    ProviderOptions::Codex(CodexProviderOptions {
        binary_path: String::new(),
        home_path: String::new(),
        allow_bypass_permissions: true,
        extra_args: Vec::new(),
        debug_log: false,
        custom_api: None,
    })
}

fn antigravity_options() -> ProviderOptions {
    ProviderOptions::Antigravity(AntigravityProviderOptions {
        binary_path: String::new(),
        allow_bypass_permissions: true,
        auto_allow_mcp_in_auto_mode: false,
        extra_args: Vec::new(),
        debug_log: false,
        custom_api: None,
    })
}

fn acp_options(preset: &str, command: &str, args: Vec<String>) -> ProviderOptions {
    ProviderOptions::Acp(AcpProviderOptions {
        preset: Some(preset.to_string()),
        command: command.to_string(),
        args,
        debug_log: false,
        custom_api: None,
    })
}

fn sample_antigravity_live_options() -> Vec<ChatConfigOption> {
    vec![
        select_opt(
            "mode",
            "Mode",
            "default",
            &[
                ("default", "Default"),
                ("accept-edits", "Accept edits"),
                ("auto", "Auto"),
                ("plan", "Plan"),
            ],
        ),
        select_opt(
            "model",
            "Model",
            "gemini-4-neon",
            &[
                ("gemini-4-neon", "Gemini 4 Neon"),
                ("claude-opus-5-5", "Claude Opus 5.5"),
            ],
        ),
    ]
}

struct StartupHarness {
    _dir: TempDir,
    db: Database,
    runtime: Arc<ChatRuntime>,
    ws_id: WorkspaceId,
    ws_dir: PathBuf,
    pending_map: Arc<Mutex<HashMap<ChatId, PendingChatOptions>>>,
    template_cache: Arc<ProviderOptionTemplateCache>,
}

struct RecordingStartupHarness {
    h: StartupHarness,
    next_options: Arc<Mutex<Vec<ChatConfigOption>>>,
    config_calls: Arc<Mutex<Vec<(String, String)>>>,
}

impl StartupHarness {
    async fn new(ws_id: &str, factory: Arc<dyn AgentClientFactory>) -> Self {
        let dir = TempDir::new().expect("tempdir");
        let db = Database::open_in_memory().expect("db");
        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
        let html_renders =
            Arc::new(HtmlRenderStore::open(dir.path().join("html")).expect("html renders"));
        let mut config = ChatRuntimeConfig::new(db.clone(), blobs, html_renders);
        config.client_factory = Some(factory);

        let runtime = ChatRuntime::start(config).await.expect("start runtime");
        let ws_dir = dir.path().join("repo");
        fs::create_dir_all(&ws_dir).expect("create repo dir");

        let ws = test_workspace(ws_id, "Repo", ws_dir.to_string_lossy().to_string());
        let ws_id = ws.id.clone();
        db.write(move |db| db.upsert_workspace(&ws, Some(0)))
            .await
            .expect("insert workspace");

        Self {
            _dir: dir,
            db,
            runtime,
            ws_id,
            ws_dir,
            pending_map: Arc::new(Mutex::new(HashMap::new())),
            template_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    async fn with_recording_options(ws_id: &str, ext_id: &'static str) -> RecordingStartupHarness {
        let next_options: Arc<Mutex<Vec<ChatConfigOption>>> = Arc::new(Mutex::new(Vec::new()));
        let config_calls: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let (opts_f, calls_f) = (Arc::clone(&next_options), Arc::clone(&config_calls));

        let factory = fn_client_factory(move |_req| {
            let calls = Arc::clone(&calls_f);

            let (client, rx, _handle) = ScriptedAgentClient::builder()
                .external_chat_id(ext_id)
                .config_options(opts_f.lock().clone())
                .on_set_config_option(move |config_id, value, opts| {
                    calls.lock().push((config_id.clone(), value.clone()));

                    for opt in opts.iter_mut() {
                        if opt.id.eq_ignore_ascii_case(&config_id) {
                            opt.current_value = value.clone();
                        }
                    }

                    Ok(opts.clone())
                })
                .build();

            Ok((Arc::new(client) as SharedAgentClient, rx))
        });

        RecordingStartupHarness {
            h: Self::new(ws_id, factory).await,
            next_options,
            config_calls,
        }
    }

    async fn save_provider(&self, provider: &ProviderConfig, ts: u64) {
        let seed = provider.clone();
        self.db
            .write(move |db| db.upsert_provider(&seed, ts))
            .await
            .expect("save provider");
    }

    async fn create_chat(&self, provider: &ProviderConfig) -> ChatRecord {
        self.runtime
            .create_local_chat(
                &self.ws_id,
                provider,
                self.ws_dir.to_string_lossy().to_string(),
                None,
            )
            .await
            .expect("create local chat")
    }

    fn queue_opt(&self, chat_id: &ChatId, key: &str, value: &str) {
        self.pending_map
            .lock()
            .entry(chat_id.clone())
            .or_default()
            .set_config_option(key.to_string(), value.to_string());
    }

    async fn start_chat(
        &self,
        chat_id: &ChatId,
        provider: &ProviderConfig,
    ) -> Result<Arc<ActiveChat>, PromptActionError> {
        start_or_reconnect_chat(
            &self.runtime,
            &self.db,
            &self.pending_map,
            &self.template_cache,
            chat_id,
            &self.ws_id,
            provider,
            false,
        )
        .await
    }
}

fn seed_workspace_db(path: &Path, ws_id: &str, name: &str) {
    let ws = test_workspace(ws_id, name, format!("/tmp/{ws_id}"));
    let (db, ()) = Database::open_and_hydrate(path, move |db| db.upsert_workspace(&ws, Some(0)))
        .expect("open db");
    drop(db);
}

#[test]
fn startup_targets_reconcile_antigravity_defaults_imported_models_and_acp_safety() {
    let antigravity = test_provider(
        "antigravity",
        "Antigravity",
        "antigravity",
        true,
        antigravity_options(),
        Some(ProviderModelSettings {
            default_mode: None,
            default_model: Some("claude-opus-5-5".to_string()),
            ..ProviderModelSettings::default()
        }),
        0,
    );

    let generic_acp = test_provider(
        "opencode",
        "OpenCode",
        "opencode",
        false,
        acp_options("opencode", "opencode", vec!["acp".to_string()]),
        None,
        5,
    );

    let live = sample_antigravity_live_options();

    for (provider, saved_mode, saved_model, expected_mode, expected_model) in [
        (
            &antigravity,
            None,
            Some("gemini-4-neon-xhigh"),
            Some("auto"),
            Some("gemini-4-neon"),
        ),
        (
            &antigravity,
            Some("ask"),
            None,
            Some("default"),
            Some("claude-opus-5-5"),
        ),
        (&generic_acp, Some("nonexistent-mode"), None, None, None),
        (
            &antigravity,
            Some("full-access"),
            None,
            Some("full-access"),
            Some("claude-opus-5-5"),
        ),
    ] {
        let pre = PreStartChatOptions {
            saved_mode: saved_mode.map(str::to_string),
            saved_model: saved_model.map(str::to_string),
            saved_thought_level: None,
        };

        assert_eq!(
            resolve_startup_mode_target(provider, &pre, &live).as_deref(),
            expected_mode
        );

        if expected_model.is_some() {
            assert_eq!(
                resolve_startup_model_target(provider, &pre, &live).as_deref(),
                expected_model
            );
        }
    }
}

#[test]
fn background_task_output_loader_reads_direct_file_uri_and_preview_fallback() {
    let dir = TempDir::new().expect("tempdir");
    let log_path = dir.path().join("task-101.log");
    fs::write(&log_path, "line 1\nline 2\n").expect("write log");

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

    let mut uri_task = snap.summary;
    uri_task.output_file = Some(uri);
    let uri_snap = load_background_task_output_blocking(ChatId::from("c-1"), uri_task, None);
    assert_eq!(uri_snap.chunks.len(), 1);
    assert!(uri_snap.chunks[0].text.contains("line 2"));

    let mut fallback_task = uri_snap.summary;
    fallback_task.output_file = Some("missing-file.log".to_string());
    let fallback_snap =
        load_background_task_output_blocking(ChatId::from("c-1"), fallback_task, None);
    assert_eq!(fallback_snap.chunks.len(), 1);
    assert_eq!(fallback_snap.chunks[0].text, "fallback preview");
}

#[tokio::test]
async fn startup_model_switch_failure_aborts_explicit_and_default_models_but_tolerates_stale_saved_model()
 {
    let reject_error = Arc::new(Mutex::new(Some((
        false,
        "Model 'deepseek-flash' not found".to_string(),
    ))));
    let model_calls = Arc::new(Mutex::new(Vec::new()));
    let (reject_f, calls_f) = (Arc::clone(&reject_error), Arc::clone(&model_calls));

    let (factory, _handle) = ScriptedAgentClient::builder()
        .external_chat_id("ext-claude-1")
        .config_options(vec![select_opt(
            "model",
            "Model",
            "default",
            &[("default", "Default (recommended)")],
        )])
        .default_turn(|_| {
            TurnScript::Fail(ChatError::internal(
                "send_prompt must not be invoked when startup model switch fails",
            ))
        })
        .on_set_config_option(move |config_id, value, _opts| {
            if config_id.eq_ignore_ascii_case("model") {
                calls_f.lock().push(value);

                if let Some((is_auth, msg)) = reject_f.lock().clone() {
                    return Err(if is_auth {
                        ChatError::auth_required(msg)
                    } else {
                        ChatError::internal(msg)
                    });
                }
            }

            Ok(Vec::new())
        })
        .build_factory();

    let h = StartupHarness::new("ws-claude-model-err", factory).await;

    let mut provider = test_provider(
        "claude-custom",
        "Claude Custom",
        "claudecode",
        false,
        claude_options("claude"),
        Some(ProviderModelSettings {
            custom_models: vec![CustomModelEntry {
                slug: "deepseek-flash".to_string(),
                name: Some("deepseek-flash".to_string()),
                options: None,
            }],
            ..ProviderModelSettings::default()
        }),
        1,
    );
    h.save_provider(&provider, 1).await;

    // 1. Queued custom model failure aborts startup instead of falling back to default.
    let chat_1 = h.create_chat(&provider).await;
    h.queue_opt(&chat_1.chat_id, "model", "deepseek-flash");

    let err = h
        .start_chat(&chat_1.chat_id, &provider)
        .await
        .err()
        .expect("queued model failure must abort");
    assert_eq!(err.message, "Model 'deepseek-flash' not found");
    assert!(!err.is_auth_required);
    assert!(!h.pending_map.lock().contains_key(&chat_1.chat_id));
    assert!(h.template_cache.lock().contains_key(&provider.id));
    assert_eq!(*model_calls.lock(), vec!["deepseek-flash".to_string()]);

    // 2. Provider default_model failure on a fresh chat aborts startup and preserves AuthRequired.
    *reject_error.lock() = Some((
        true,
        "Authentication failed. Please check your API credentials.".to_string(),
    ));
    model_calls.lock().clear();
    provider.models.as_mut().unwrap().default_model = Some("deepseek-flash".to_string());
    h.save_provider(&provider, 2).await;

    let chat_2 = h.create_chat(&provider).await;

    let auth_err = h
        .start_chat(&chat_2.chat_id, &provider)
        .await
        .err()
        .expect("provider default_model failure must abort");
    assert!(auth_err.is_auth_required);
    assert_eq!(*model_calls.lock(), vec!["deepseek-flash".to_string()]);

    // 3. Stale historical saved_model on a resumed chat falls back gracefully without aborting.
    *reject_error.lock() = Some((false, "Model 'retired-model' not found".to_string()));
    model_calls.lock().clear();

    provider
        .models
        .as_mut()
        .unwrap()
        .custom_models
        .push(CustomModelEntry {
            slug: "retired-model".to_string(),
            name: None,
            options: None,
        });

    let chat_3 = h.create_chat(&provider).await;
    let resumed_id = chat_3.chat_id.clone();

    h.db.write(move |db| {
        db.update_chat(
            &resumed_id,
            &ChatRecordPatch {
                last_model_id: FieldPatch::Set("retired-model".to_string()),
                ..ChatRecordPatch::default()
            },
        )
    })
    .await
    .expect("persist stale saved model");

    let active_3 = h
        .start_chat(&chat_3.chat_id, &provider)
        .await
        .expect("stale saved_model should fall back gracefully");
    assert!(active_3.is_live());
    assert_eq!(*model_calls.lock(), vec!["retired-model".to_string()]);
}

#[tokio::test]
async fn startup_preserves_prestart_thought_level_when_provider_has_default_model() {
    let codex_opts = |model: &str, effort: &str| {
        vec![
            select_opt(
                "mode",
                "Mode",
                "auto",
                &[("auto", "Auto"), ("plan", "Plan")],
            ),
            select_opt(
                "model",
                "Model",
                model,
                &[("gpt-5.3-codex", "GPT-5.3 Codex"), ("gpt-5.4", "GPT-5.4")],
            ),
            select_opt(
                "thought_level",
                "Reasoning",
                effort,
                &[
                    ("low", "Low"),
                    ("medium", "Medium"),
                    ("high", "High"),
                    ("xhigh", "Extra High"),
                ],
            ),
        ]
    };

    let RecordingStartupHarness {
        h,
        next_options,
        config_calls,
    } = StartupHarness::with_recording_options("ws-codex-effort", "thread-codex-1").await;
    *next_options.lock() = codex_opts("gpt-5.3-codex", "medium");

    let provider = test_provider(
        "codex",
        "Codex",
        "codex",
        true,
        codex_options(),
        Some(ProviderModelSettings {
            default_model: Some("gpt-5.4".to_string()),
            default_thought_level: Some("high".to_string()),
            ..ProviderModelSettings::default()
        }),
        2,
    );
    h.save_provider(&provider, 1).await;

    // 1. Pre-start thought_level is kept when startup also switches to default_model.
    let chat_a = h.create_chat(&provider).await;
    h.queue_opt(&chat_a.chat_id, "thought_level", "xhigh");
    let active_a = h
        .start_chat(&chat_a.chat_id, &provider)
        .await
        .expect("chat_a");

    assert_eq!(
        *config_calls.lock(),
        vec![
            ("model".to_string(), "gpt-5.4".to_string()),
            ("thought_level".to_string(), "xhigh".to_string()),
        ]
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

    // 2. Matching backend model + pre-start thought_level emits no redundant RPCs and persists.
    *next_options.lock() = codex_opts("gpt-5.4", "medium");
    config_calls.lock().clear();

    let chat_b = h.create_chat(&provider).await;
    h.queue_opt(&chat_b.chat_id, "thought_level", "medium");
    let active_b = h
        .start_chat(&chat_b.chat_id, &provider)
        .await
        .expect("chat_b");
    assert!(config_calls.lock().is_empty());
    assert_eq!(
        find_config_option_value(&active_b.config_options(), "thought_level").as_deref(),
        Some("medium")
    );
    let chat_b_id = chat_b.chat_id.clone();

    let persisted_b =
        h.db.read(move |db| db.get_chat(&chat_b_id))
            .await
            .expect("read chat_b")
            .expect("chat_b record");
    assert_eq!(persisted_b.last_thought_level.as_deref(), Some("medium"));

    // 3. Fresh chat without pre-start thought_level applies configured default_thought_level.
    config_calls.lock().clear();
    let chat_c = h.create_chat(&provider).await;
    let active_c = h
        .start_chat(&chat_c.chat_id, &provider)
        .await
        .expect("chat_c");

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
    let RecordingStartupHarness {
        h,
        next_options,
        config_calls,
    } = StartupHarness::with_recording_options("ws-claude-acp-effort", "ext-session-1").await;

    let claude = test_provider(
        "claude",
        "Claude Code",
        "claudecode",
        true,
        claude_options(""),
        Some(ProviderModelSettings {
            default_model: Some("claude-sonnet-4-6".to_string()),
            default_thought_level: Some("high".to_string()),
            ..ProviderModelSettings::default()
        }),
        1,
    );
    h.save_provider(&claude, 1).await;

    *next_options.lock() = vec![
        select_opt("mode", "Mode", "auto", &[("auto", "Auto")]),
        select_opt(
            "model",
            "Model",
            "claude-sonnet-4-6",
            &[("claude-sonnet-4-6", "Claude Sonnet 4.6")],
        ),
        select_opt(
            "thought_level",
            "Effort",
            "high",
            &[("low", "Low"), ("medium", "Medium"), ("high", "High")],
        ),
    ];

    // 1. Claude pushes direct pre-start "high" even when placeholder matches.
    let chat_1 = h.create_chat(&claude).await;
    h.queue_opt(&chat_1.chat_id, "thought_level", "high");
    let _ = h
        .start_chat(&chat_1.chat_id, &claude)
        .await
        .expect("claude 1");
    assert_eq!(
        *config_calls.lock(),
        vec![("thought_level".to_string(), "high".to_string())]
    );

    // 2. Claude pushes configured default_thought_level="high" on startup too.
    config_calls.lock().clear();
    let chat_2 = h.create_chat(&claude).await;
    let _ = h
        .start_chat(&chat_2.chat_id, &claude)
        .await
        .expect("claude 2");
    assert_eq!(
        *config_calls.lock(),
        vec![("thought_level".to_string(), "high".to_string())]
    );

    // 3. Generic ACP server exposing a custom thought-level ID preserves pre-start selection.
    let acp = test_provider(
        "custom-acp",
        "Custom ACP",
        "acp",
        false,
        acp_options("custom", "custom-acp", Vec::new()),
        Some(ProviderModelSettings {
            default_model: Some("acp-model-2".to_string()),
            default_thought_level: Some("high".to_string()),
            ..ProviderModelSettings::default()
        }),
        5,
    );
    h.save_provider(&acp, 2).await;

    *next_options.lock() = vec![
        select_opt("mode", "Mode", "default", &[("default", "Default")]),
        select_opt(
            "model",
            "Model",
            "acp-model-1",
            &[
                ("acp-model-1", "ACP Model 1"),
                ("acp-model-2", "ACP Model 2"),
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
    let acp_chat = h.create_chat(&acp).await;
    h.queue_opt(&acp_chat.chat_id, "thinking_level", "low");
    let active_acp = h
        .start_chat(&acp_chat.chat_id, &acp)
        .await
        .expect("acp chat");

    assert_eq!(
        *config_calls.lock(),
        vec![
            ("model".to_string(), "acp-model-2".to_string()),
            ("thinking_level".to_string(), "low".to_string()),
        ]
    );
    assert_eq!(
        find_config_option_value(&active_acp.config_options(), "thinking_level").as_deref(),
        Some("low")
    );
}

#[test]
fn open_at_creates_nmd_sqlite() {
    let dir = TempDir::new().expect("fresh dir");
    let bridge = AppRuntime::open_at(dir.path().to_path_buf()).expect("open");
    assert!(dir.path().join(DATABASE_FILE_NAME).is_file());
    drop(bridge);
}

#[test]
fn open_at_migrates_legacy_niumadev_sqlite() {
    let dir = TempDir::new().expect("legacy dir");
    let legacy_path = dir.path().join(LEGACY_DATABASE_FILE_NAME);
    seed_workspace_db(&legacy_path, "ws-legacy", "Legacy Workspace");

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
    seed_workspace_db(&legacy_path, "ws-legacy", "Legacy Workspace");
    seed_workspace_db(&current_path, "ws-current", "Current Workspace");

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
    fs::write(&img_path, TINY_PNG).expect("write png");

    let loaded = read_local_image_file(&img_path).expect("read local png");
    assert_eq!(loaded.bytes, TINY_PNG);
    assert_eq!(loaded.media_type.as_deref(), Some("image/png"));
    assert_eq!(
        loaded.file_stamp.map(|s| s.len),
        Some(TINY_PNG.len() as u64)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_image_fetcher_loads_png_and_rejects_non_image_or_bad_scheme() {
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

            let (content_type, body): (&str, &[u8]) = if req.starts_with("GET /ok.png ") {
                ("image/png", TINY_PNG)
            } else {
                ("text/html", b"<html>not an image</html>")
            };

            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(header.as_bytes()).await;
            let _ = socket.write_all(body).await;
        }
    });

    let client = build_remote_image_http_client();
    let handle = TokioHandle::current();
    assert!(fetch_remote_image_bytes("ftp://example.com/a.png", &client, &handle).is_err());

    let loaded =
        fetch_remote_image_bytes(&format!("http://{addr}/ok.png"), &client, &handle).expect("png");
    assert_eq!(loaded.bytes, TINY_PNG);
    assert_eq!(loaded.media_type.as_deref(), Some("image/png"));

    let err = fetch_remote_image_bytes(&format!("http://{addr}/page.html"), &client, &handle)
        .expect_err("HTML payload must be rejected");
    assert!(err.contains("supported image"));
    let _ = server.await;
}

#[gpui::test]
async fn foreground_runtime_chat_ops_execute_on_tokio_without_main_thread_runtime(
    cx: &mut TestAppContext,
) {
    cx.background_executor.allow_parking();
    cx.update(gpui_tokio::init);
    assert!(TokioHandle::try_current().is_err());

    let temp = TempDir::new().expect("temp dir");
    let runtime = AppRuntime::open_in_memory(temp.path()).expect("open in-memory runtime");

    let provider = runtime
        .hydrate_initial_state()
        .expect("hydrate")
        .providers
        .into_iter()
        .next()
        .expect("builtin provider");

    let ws = test_workspace(
        "ws-fg-offload",
        "Offload WS",
        temp.path().to_string_lossy().into_owned(),
    );
    runtime.upsert_workspace(&ws);

    let chat = new_local_chat_record(
        &ws.id,
        &provider,
        ws.root_path.clone(),
        Some("Cold Offload Chat"),
    );
    let chat_for_db = chat.clone();

    runtime
        .db_for_test()
        .write(move |db| db.upsert_chat(&chat_for_db))
        .await
        .expect("persist chat");

    runtime
        .seed_transcript_for_test(
            &chat.chat_id,
            vec![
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
        .await
        .expect("seed transcript");

    let AttachedChat::Live {
        prepared_snapshot, ..
    } = cx
        .update(|cx| runtime.attach_chat(&chat.chat_id, DEFAULT_HISTORY_TAIL_SIZE, cx))
        .await
        .expect("attach");
    assert_eq!(prepared_snapshot.snapshot().items.len(), 2);

    assert_eq!(
        cx.update(|cx| runtime.outline(&chat.chat_id, cx))
            .await
            .expect("outline")
            .entries
            .len(),
        1
    );
    assert_eq!(
        cx.update(|cx| runtime.load_full_transcript(&chat.chat_id, cx))
            .await
            .expect("full")
            .len(),
        2
    );
    assert_eq!(
        cx.update(|cx| runtime.load_recent_user_prompts(&chat.chat_id, 10, cx))
            .await
            .expect("prompts"),
        vec!["Check Tokio offload".to_string()]
    );

    let forked = cx
        .update(|cx| runtime.fork_local_chat(&chat.chat_id, Some("Forked".into()), None, cx))
        .await
        .expect("fork");
    assert_ne!(forked.chat_id, chat.chat_id);

    let side = cx
        .update(|cx| runtime.create_side_chat(&chat.chat_id, Some("Side".into()), cx))
        .await
        .expect("side");
    assert_eq!(side.parent_chat_id.as_ref(), Some(&chat.chat_id));
    assert!(
        cx.update(|cx| runtime.promote_side_chat(&side.chat_id, cx))
            .await
            .expect("promote")
            .is_some()
    );
}

#[gpui::test]
async fn desktop_queue_ops_map_not_found_and_validation_errors(cx: &mut TestAppContext) {
    type TestCallback<T> = Box<dyn FnOnce(T, &mut AsyncApp) + 'static>;

    async fn run_cb<T: Send + 'static>(
        cx: &mut TestAppContext,
        invoke: impl FnOnce(&mut App, TestCallback<T>),
    ) -> T {
        let (tx, rx) = oneshot::channel();

        cx.update(|cx| {
            invoke(
                cx,
                Box::new(move |val, _| {
                    let _ = tx.send(val);
                }),
            );
        });

        cx.run_until_parked();

        rx.await.expect("callback fired")
    }

    async fn update_q(
        cx: &mut TestAppContext,
        rt: &AppRuntime,
        chat_id: &ChatId,
        item_id: &str,
        text: &str,
        atts: Vec<BlobRef>,
        refs: Vec<FileReference>,
    ) -> Result<bool, String> {
        run_cb(cx, |cx, cb| {
            rt.update_queued_prompt(
                chat_id.clone(),
                item_id.into(),
                text.into(),
                atts,
                refs,
                cx,
                cb,
            );
        })
        .await
    }

    cx.background_executor.allow_parking();
    cx.update(gpui_tokio::init);
    let temp = TempDir::new().expect("temp dir");
    let runtime = AppRuntime::open_in_memory(temp.path()).expect("open runtime");

    let provider = runtime
        .hydrate_initial_state()
        .expect("hydrate")
        .providers
        .into_iter()
        .next()
        .expect("provider");

    let ws = test_workspace(
        "ws-desk-q",
        "Desk Q",
        temp.path().to_string_lossy().into_owned(),
    );
    runtime.upsert_workspace(&ws);
    let missing = ChatId::from("chat-missing-queue");

    // 1. Before runtime services are ready, update swallows to Ok(false) while steer reports Err.
    assert_eq!(
        update_q(cx, &runtime, &missing, "item-1", "text", vec![], vec![]).await,
        Ok(false)
    );
    assert_eq!(
        run_cb(cx, |cx, cb| runtime.steer_queued_prompt(
            missing.clone(),
            "item-1".into(),
            cx,
            cb
        ))
        .await,
        Err("Chat is not running".to_string())
    );

    // 2. With runtime ready, NotFound maps to Ok(default) for update/edit/resume, Err for steer.
    runtime
        .inner
        .runtime_services_ready
        .store(true, Ordering::Release);

    let atts = vec![BlobRef {
        blob_id: BlobId::from("b1"),
        media_type: "image/png".into(),
        byte_length: 4,
    }];

    let refs = vec![FileReference {
        relative_path: "a.rs".into(),
        absolute_path: format!("{}/a.rs", ws.root_path),
        reference_type: FileReferenceType::File,
    }];

    assert_eq!(
        update_q(cx, &runtime, &missing, "item-1", "text", atts, refs).await,
        Ok(false)
    );
    assert_eq!(
        run_cb(cx, |cx, cb| {
            runtime.set_queued_prompt_editing(missing.clone(), "item-1".into(), true, cx, cb);
        })
        .await,
        Ok(false)
    );
    assert_eq!(
        run_cb(cx, |cx, cb| runtime.resume_queue(missing.clone(), cx, cb)).await,
        Ok(())
    );
    assert!(
        run_cb(cx, |cx, cb| runtime.steer_queued_prompt(
            missing.clone(),
            "item-1".into(),
            cx,
            cb
        ))
        .await
        .is_err()
    );

    // 3. Attached chat: InvalidRequest (blank text) returns Err, missing item returns Ok(false).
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

    assert!(
        update_q(cx, &runtime, &chat.chat_id, "item-1", "   ", vec![], vec![])
            .await
            .is_err()
    );
    assert_eq!(
        update_q(
            cx,
            &runtime,
            &chat.chat_id,
            "item-missing",
            "valid",
            vec![],
            vec![]
        )
        .await,
        Ok(false)
    );
}

#[test]
fn provider_option_template_cache_reuses_arc_on_equal_options_and_replaces_on_change() {
    let cache: ProviderOptionTemplateCache = Mutex::new(HashMap::new());
    let provider_id = ProviderId::from("antigravity");
    let options = sample_antigravity_live_options();

    store_provider_option_template(&cache, &provider_id, options.as_slice());
    let first = cache.lock().get(&provider_id).cloned().unwrap();

    // Identical options keep the existing Arc allocation untouched.
    store_provider_option_template(&cache, &provider_id, options.as_slice());
    let second = cache.lock().get(&provider_id).cloned().unwrap();
    assert!(Arc::ptr_eq(&first, &second));

    // Empty slices never overwrite a populated template.
    store_provider_option_template(&cache, &provider_id, [].as_slice());
    let after_empty = cache.lock().get(&provider_id).cloned().unwrap();
    assert!(Arc::ptr_eq(&first, &after_empty));

    // Modified options swap in a new Arc slice.
    let mut changed = options;
    changed[0].current_value = "auto".to_string();
    store_provider_option_template(&cache, &provider_id, changed);
    let third = cache.lock().get(&provider_id).cloned().unwrap();
    assert!(!Arc::ptr_eq(&first, &third));
    assert_eq!(third[0].current_value, "auto");
}
