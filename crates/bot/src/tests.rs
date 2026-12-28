use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use chrono::{TimeZone, Utc};
use nmd_base::FieldPatch;
use nmd_base::id::{
    BotAutomationId, BotAutomationRunId, BotId, ChatId, ExternalChatId, ProviderId, WorkspaceId,
};
use nmd_chat::active_chat::PromptInjector;
use nmd_chat::agent_client::{
    BoxFuture, ClientCapabilities, ClientEvent, SharedAgentClient, TranscriptEvent,
};
use nmd_chat::harness::{InstructionShimFile, MockHarness};
use nmd_chat::host_events::{HostAttentionType, HostEvent};
use nmd_chat::mcp::{
    BotMcpContext, BuiltinMcpEndpoint, BuiltinMcpGrant, HTML_RENDER_TOOL_NAME,
    post_mcp_loopback_request,
};
use nmd_chat::runtime::{AgentClientFactory, ChatRuntimeConfig, ensure_default_providers_in_db};
use nmd_chat::test_support::{
    ScriptedAgentClient, ScriptedAgentFactoryExt, TurnScript, fn_client_factory,
};
use nmd_chat::{ChatError, ChatRuntime};
use nmd_protocol::bot::{
    BotActorType, BotAutomationPipeline, BotAutomationPrecheck, BotAutomationPrecheckResult,
    BotAutomationRecord, BotAutomationRunRecord, BotAutomationRunStatus, BotAutomationSchedule,
    BotAutomationTargetMode, BotAutomationTriggerType, BotItemEventType, BotItemLink,
    BotItemLinkType, BotItemQuestion, BotItemStatus, BotPipelineItemStatus,
    BotPipelineSummaryConfig, BotPipelineTarget, BotPipelineTaskStatus, BotRecord, BotRecordPatch,
    BotScriptErrorEntry, BotScriptItem, BotScriptMode, BotSessionMode, BotSummary, BotSummaryMode,
};
use nmd_protocol::chat::{
    ChatBackendMeta, ChatConfigOption, ConfigSelectOption, TranscriptItem, TurnOutcome,
};
use nmd_protocol::workspace::{ChatLifecycle, ChatType};
use nmd_storage::blob_store::BlobStore;
use nmd_storage::html_render_store::HtmlRenderStore;
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::ChatRecord;
use nmd_storage::secret_cipher::SecretCipher;
use nmd_storage::{DEFAULT_BOT_AUTOMATION_RUNS_RETENTION, Database};
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tokio::sync::{Notify, watch};
use tokio::time::{sleep, timeout};

use crate::error::{BotError, BotResult};
use crate::home::{
    AGENTS_FILE_NAME, BotHomeFiles, MEMORY_FILE_NAME, MEMORY_TOPICS_DIR, SKILLS_DIR,
    SOUL_FILE_NAME, allocate_unique_slug, atomic_write_text, extract_specialty_preview,
    initialize_bot_home, is_starter_soul, is_valid_bot_slug, resolve_bot_home_dir,
    resolve_home_subpath, slugify_bot_name,
};
use crate::items::{
    BotItemRef, CreateBotItemRequest, UpdateBotItemRequest, sanitize_item_question,
    validate_item_create,
};
use crate::mcp_tools::{
    BOT_AUTOMATION_CREATE_TOOL_NAME, BOT_AUTOMATION_LIST_TOOL_NAME,
    BOT_AUTOMATION_UPDATE_TOOL_NAME, BOT_ITEM_ADD_TOOL_NAME, BOT_ITEM_LIST_TOOL_NAME,
    BOT_ITEM_SHOW_TOOL_NAME, BOT_ITEM_UPDATE_TOOL_NAME, BOT_MEMORY_FORGET_TOOL_NAME,
};
use crate::memory_guard::{BotMemoryGuard, normalize_memory_line_key};
use crate::pipeline::{
    AutomationPipelineExecutor, PipelineTargetExecutionRequest, PipelineTaskOutcome,
};
use crate::preamble::{
    BotContextUpdateInput, MAX_INLINE_MEMORY_LINES, MEMORY_FENCE_END, MEMORY_FENCE_START,
    build_bot_context_update, build_bot_preamble, build_fenced_memory_block,
};
use crate::precheck::{
    MAX_JSON_SCRIPT_STDOUT_BYTES, MAX_PRECHECK_OUTPUT_BYTES, MAX_PRECHECK_TIMEOUT_SECS,
    SCRIPT_EXIT_NOOP, ScriptEvaluation, evaluate_script_outcome, format_script_error_entry,
    precheck_passed, resolve_script_cwd, run_precheck,
};
use crate::schedule::{
    MAX_JITTER_SECS, compute_deterministic_jitter_ms, compute_next_run_at_ms, describe_schedule,
    parse_schedule_timezone, validate_schedule,
};
use crate::scheduler::{
    AutomationPrecheckRunner, AutomationRunDispatcher, AutomationSchedulerConfig,
    AutomationSchedulerService, SCRIPT_ERROR_ALERT_COOLDOWN_MS, SchedulerClock,
    automation_run_correlation_id,
};
use crate::service::{
    BotRuntimeService, BotServiceConfig, CreateBotAutomationRequest, CreateBotChatRequest,
    CreateBotInput, UpdateBotAutomationRequest,
};
use crate::template::{
    SummaryTargetValues, TemplateContext, default_scratch_dir_for_cwd, render_template,
    render_template_strict, resolve_report_path,
};

fn sample_bot_record(first_run: bool) -> BotRecord {
    BotRecord {
        id: BotId::from("bot-1"),
        name: "Scout".to_string(),
        slug: "scout".to_string(),
        workspace_id: WorkspaceId::from("ws-bot-1"),
        provider_id: ProviderId::from("claude"),
        model_override: None,
        thought_level_override: None,
        permission_mode: None,
        avatar_emoji: None,
        avatar_color: None,
        home_chat_id: None,
        first_run,
        paused: false,
        sort_order: 0,
        config: json!({}),
        created_at_ms: 1,
        updated_at_ms: 1,
    }
}

struct TestBotStack {
    _dir: TempDir,
    db: Database,
    chat_runtime: Arc<ChatRuntime>,
    service: BotRuntimeService,
    provider_id: ProviderId,
}

fn failing_client_factory() -> Arc<dyn AgentClientFactory> {
    fn_client_factory(|_req| {
        Err(ChatError::not_ready(
            "test runtime has no agent client factory",
        ))
    })
}

impl TestBotStack {
    async fn start() -> Self {
        Self::start_with_factory(failing_client_factory()).await
    }

    async fn start_with_factory(factory: Arc<dyn AgentClientFactory>) -> Self {
        let dir = TempDir::new().expect("temp dir");
        let db = Database::open_in_memory().expect("in-memory sqlite");
        let cipher = Arc::new(SecretCipher::ephemeral());
        let harnesses = MockHarness::registry_with_default_profiles();
        let provider_id = harnesses.default_builtin_providers()[0].id.clone();
        let harnesses_for_seed = Arc::clone(&harnesses);

        db.write(move |db| {
            ensure_default_providers_in_db(db, &harnesses_for_seed)?;
            Ok(())
        })
        .await
        .expect("seed default providers");

        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
        let html_renders =
            Arc::new(HtmlRenderStore::open(dir.path().join("html")).expect("html renders"));
        let mut cfg = ChatRuntimeConfig::new(db.clone(), blobs, html_renders, harnesses);
        cfg.cipher = cipher;
        cfg.client_factory = Some(factory);
        let chat_runtime = ChatRuntime::start(cfg).await.expect("start chat runtime");

        let service = BotRuntimeService::start(BotServiceConfig {
            db: db.clone(),
            chat_runtime: Arc::clone(&chat_runtime),
            bots_root: dir.path().join("bots"),
        })
        .await
        .expect("start bot service");

        Self {
            _dir: dir,
            db,
            chat_runtime,
            service,
            provider_id,
        }
    }

    async fn create_bot(
        &self,
        name: &str,
        description: Option<&str>,
        avatar_emoji: Option<&str>,
    ) -> BotSummary {
        self.service
            .create_bot(CreateBotInput {
                name: name.to_string(),
                description: description.map(str::to_string),
                provider_id: self.provider_id.clone(),
                model_override: None,
                thought_level_override: None,
                permission_mode: None,
                avatar_emoji: avatar_emoji.map(str::to_string),
                avatar_color: None,
            })
            .await
            .expect("create bot")
    }

    fn issue_grant(
        &self,
        chat_id: &ChatId,
        home_dir: &Path,
        bot_context: Option<BotMcpContext>,
    ) -> BuiltinMcpEndpoint {
        self.chat_runtime
            .mcp_server()
            .expect("builtin mcp started")
            .issue_grant(BuiltinMcpGrant {
                chat_id: chat_id.clone(),
                workspace_roots: vec![home_dir.to_path_buf()],
                allow_file_read: false,
                bot_context,
            })
            .expect("issue grant")
    }

    async fn seed_chat(
        &self,
        chat_id: &ChatId,
        workspace_id: &WorkspaceId,
        cwd: &Path,
        title: &str,
        hibernated: bool,
        tab_order: i64,
    ) -> (ChatRecord, ProviderConfig) {
        let provider = self
            .chat_runtime
            .harnesses()
            .default_builtin_providers()
            .into_iter()
            .find(|p| p.id == self.provider_id)
            .expect("provider");

        let record = ChatRecord {
            chat_id: chat_id.clone(),
            workspace_id: workspace_id.clone(),
            provider_id: Some(provider.id.clone()),
            provider_type: provider.ty(),
            external_chat_id: ExternalChatId::from(format!("ext-{}", chat_id.as_str())),
            cwd: cwd.to_string_lossy().into_owned(),
            title: title.to_string(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated,
            pinned: false,
            chat_type: ChatType::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            pending_handoff_text: None,
            tab_order,
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta::default(),
            created_at_ms: tab_order as u64 + 1,
            updated_at_ms: tab_order as u64 + 1,
            last_activity_at_ms: None,
            archived_at_ms: None,
        };
        let write = record.clone();
        self.db
            .write(move |db| db.upsert_chat(&write))
            .await
            .expect("upsert chat");

        (record, provider)
    }

    async fn shutdown(self) {
        self.service.shutdown().await;
        self.chat_runtime.shutdown().await;
    }
}

async fn call_mcp_tool(ep: &BuiltinMcpEndpoint, id: u64, name: &str, arguments: Value) -> Value {
    post_mcp_loopback_request(
        &ep.url,
        &ep.token,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        }),
    )
    .await
    .expect("mcp tool call")
}

async fn wait_until<F, Fut>(attempts: usize, step_ms: u64, mut check: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    for _ in 0..attempts {
        if check().await {
            return true;
        }
        sleep(Duration::from_millis(step_ms)).await;
    }

    false
}

#[allow(clippy::too_many_arguments)]
fn sample_automation(
    id: &BotAutomationId,
    bot_id: &BotId,
    name: &str,
    prompt: &str,
    schedule: BotAutomationSchedule,
    precheck: Option<BotAutomationPrecheck>,
    missed_run_grace_ms: u64,
    next_run_at_ms: u64,
    created_at_ms: u64,
) -> BotAutomationRecord {
    BotAutomationRecord {
        id: id.clone(),
        bot_id: bot_id.clone(),
        name: name.to_string(),
        prompt: prompt.to_string(),
        once: schedule.is_once(),
        schedule,
        timezone: Some("UTC".to_string()),
        target_mode: BotAutomationTargetMode::NewChat,
        precheck,
        pipeline: None,
        enabled: true,
        missed_run_grace_ms,
        next_run_at_ms: Some(next_run_at_ms),
        last_run_at_ms: None,
        created_at_ms,
        updated_at_ms: created_at_ms,
    }
}

#[test]
fn slug_validation_allocation_and_path_traversal_guards() {
    assert!(is_valid_bot_slug("scout"));
    assert!(is_valid_bot_slug("release-bot-2"));
    assert!(!is_valid_bot_slug(""));
    assert!(!is_valid_bot_slug("-leading"));
    assert!(!is_valid_bot_slug("trailing-"));
    assert!(!is_valid_bot_slug("double--hyphen"));
    assert!(!is_valid_bot_slug("Upper"));
    assert!(!is_valid_bot_slug("../escape"));
    assert!(!is_valid_bot_slug("a/b"));

    assert_eq!(slugify_bot_name("Release Scout!!"), "release-scout");
    assert_eq!(slugify_bot_name("   "), "bot");
    let taken = ["scout", "scout-2"];

    let allocated = allocate_unique_slug("Scout", |slug| taken.contains(&slug));
    assert_eq!(allocated, "scout-3");

    let dir = TempDir::new().expect("temp dir");
    let bots_root = dir.path().join("bots");
    let home_dir = resolve_bot_home_dir(&bots_root, "scout").expect("valid home dir");
    assert!(resolve_bot_home_dir(&bots_root, "../outside").is_err());

    let shims = [InstructionShimFile {
        filename: "SHIM.md",
        content: "@AGENTS.md\n",
    }];
    initialize_bot_home(&home_dir, "Scout", None, &shims).expect("init home");

    assert!(home_dir.join(SOUL_FILE_NAME).is_file());
    assert!(home_dir.join(MEMORY_FILE_NAME).is_file());
    assert!(home_dir.join(AGENTS_FILE_NAME).is_file());
    assert!(home_dir.join("SHIM.md").is_file());
    assert_eq!(
        fs::read_to_string(home_dir.join("SHIM.md")).expect("read shim"),
        "@AGENTS.md\n"
    );
    assert!(home_dir.join(MEMORY_TOPICS_DIR).is_dir());
    assert!(home_dir.join(SKILLS_DIR).is_dir());

    assert!(resolve_home_subpath(&home_dir, "memory/notes.md").is_ok());
    assert!(resolve_home_subpath(&home_dir, "../escape.txt").is_err());
    assert!(resolve_home_subpath(&home_dir, "memory/../../escape.txt").is_err());
    assert!(resolve_home_subpath(&home_dir, "").is_err());
    let starter = fs::read_to_string(home_dir.join(SOUL_FILE_NAME)).expect("read starter soul");
    assert!(is_starter_soul(&starter));
    assert_eq!(extract_specialty_preview(&starter), None);

    let custom_soul = "# Scout\n\nWatches CI builds and summarizes flaky tests.\n";
    assert!(!is_starter_soul(custom_soul));
    assert_eq!(
        extract_specialty_preview(custom_soul).as_deref(),
        Some("Watches CI builds and summarizes flaky tests.")
    );
}

#[test]
fn memory_guard_restores_unauthorized_deletions_accepts_additions_and_forgets() {
    let mut guard = BotMemoryGuard::new();
    let bot_id = BotId::from("bot-mem");
    assert_eq!(
        normalize_memory_line_key("  -  Prefers   Rust  "),
        Some("prefers rust".to_string())
    );
    assert_eq!(normalize_memory_line_key("# Heading"), None);
    assert_eq!(normalize_memory_line_key("> Quote"), None);
    let initial = "# Memory\n\n- Prefers Rust over Python\n- Release branch is main\n";
    guard.seed(bot_id.clone(), initial);

    // Model deletes one line and adds a new line directly in MEMORY.md.
    let edited_by_model = "# Memory\n\n- Prefers Rust over Python\n- Uses cargo nextest\n";
    let outcome = guard.reconcile_after_turn(&bot_id, edited_by_model);

    assert!(outcome.needs_write_back);
    assert_eq!(
        outcome.restored_lines,
        vec!["- Release branch is main".to_string()]
    );
    assert_eq!(
        outcome.added_lines,
        vec!["- Uses cargo nextest".to_string()]
    );
    assert!(outcome.final_text.contains("- Release branch is main"));
    assert!(outcome.final_text.contains("- Uses cargo nextest"));
    assert!(outcome.history_diff.is_some());

    // Controlled forget removes matching line without restoration on next turn.
    let too_short = guard.apply_forget(&bot_id, &outcome.final_text, "is");
    assert!(too_short.is_err());
    let forgot = guard
        .apply_forget(&bot_id, &outcome.final_text, "release branch")
        .expect("forget line");
    assert_eq!(
        forgot.removed_lines,
        vec!["- Release branch is main".to_string()]
    );
    assert!(!forgot.after_text.contains("Release branch is main"));

    // Next turn sees no missing lines because baseline advanced on forget.
    let follow_up = guard.reconcile_after_turn(&bot_id, &forgot.after_text);
    assert!(!follow_up.needs_write_back);
    assert!(follow_up.restored_lines.is_empty());

    // Owner save can freely delete lines without restoration.
    let owner_diff = guard.apply_owner_save(&bot_id, &forgot.after_text, "# Memory\n");
    assert!(owner_diff.is_some());
    let after_owner = guard.reconcile_after_turn(&bot_id, "# Memory\n");
    assert!(!after_owner.needs_write_back);
}

#[test]
fn preamble_and_incremental_context_update_builders() {
    let mut long_memory = String::from("# Memory\n");

    for idx in 1..=(MAX_INLINE_MEMORY_LINES + 10) {
        long_memory.push_str(&format!("- Entry {idx}\n"));
    }

    let fenced =
        build_fenced_memory_block(&long_memory, &["deploy.md".to_string()]).expect("fenced memory");
    assert!(fenced.contains(MEMORY_FENCE_START));
    assert!(fenced.contains(MEMORY_FENCE_END));
    assert!(fenced.contains("Showing first"));
    assert!(fenced.contains("memory/deploy.md"));
    let bot = sample_bot_record(true);

    let files = BotHomeFiles {
        soul: "# Scout\n\nTracks regressions.".to_string(),
        memory: "- Prefers concise updates\n".to_string(),
        memory_topics: vec!["ci.md".to_string()],
    };
    let preamble = build_bot_preamble(&bot, &files, BotSessionMode::Normal, &[], &[]);
    assert!(preamble.contains("You are Scout"));
    assert!(preamble.contains("<bot-soul>"));
    assert!(preamble.contains(MEMORY_FENCE_START));
    assert!(preamble.contains("<bot-first-run>"));
    assert!(preamble.contains("bot_memory_forget"));

    let ro_preamble = build_bot_preamble(&bot, &files, BotSessionMode::ReadOnly, &[], &[]);
    assert!(ro_preamble.contains("read-only mode"));

    let no_change = build_bot_context_update(BotContextUpdateInput::default());
    assert!(no_change.is_none());
    let restored = vec!["- Keep me".to_string()];

    let update = build_bot_context_update(BotContextUpdateInput {
        updated_soul: Some("# Scout\n\nUpdated role."),
        restored_memory_lines: &restored,
        ..BotContextUpdateInput::default()
    })
    .expect("context update");
    assert!(update.contains("<bot-soul-updated>"));
    assert!(update.contains("[NiuMaDev Memory Guard]"));
    assert!(update.contains("- Keep me"));
}

#[tokio::test]
async fn bot_service_home_prompt_injector_memory_guard_mcp_and_undo_e2e() {
    let stack = TestBotStack::start().await;
    let created = stack.create_bot("Scout", None, Some("S")).await;

    assert_eq!(created.bot.slug, "scout");
    assert!(created.bot.first_run);
    assert_eq!(created.specialty_preview, None);

    // BotHome workspace must stay hidden from standard workspace listings.
    let standard_workspaces = stack
        .db
        .read(|db| db.list_workspaces())
        .await
        .expect("list standard workspaces");

    assert!(
        standard_workspaces
            .iter()
            .all(|ws| ws.id != created.bot.workspace_id)
    );

    let catalog = stack.service.catalog_snapshot();
    assert_eq!(catalog.bots.len(), 1);
    assert_eq!(catalog.bots[0].bot.id, created.bot.id);

    // 1. Test PromptInjector: slash commands are skipped, failed turn rolls back, completed turn
    //    commits, steady-state turn returns None, external edit triggers incremental update.
    let chat_id = ChatId::from("chat-bot-e2e");
    let ws_id = created.bot.workspace_id.clone();
    let injector = Arc::clone(stack.service.turn_context());

    assert!(
        injector
            .prepare_prompt_prefix(&chat_id, &ws_id, "/compact")
            .await
            .is_none()
    );

    let first_attempt = injector
        .prepare_prompt_prefix(&chat_id, &ws_id, "Hello")
        .await
        .expect("first turn preamble");
    assert!(first_attempt.contains("You are Scout"));
    assert!(first_attempt.contains("<bot-first-run>"));

    // Simulate failed turn: next retry still receives the full preamble.
    injector
        .on_turn_finished(&chat_id, &ws_id, TurnOutcome::Error)
        .await;
    let retry_attempt = injector
        .prepare_prompt_prefix(&chat_id, &ws_id, "Hello again")
        .await
        .expect("retry preamble after error");
    assert!(retry_attempt.contains("You are Scout"));
    injector
        .on_turn_finished(&chat_id, &ws_id, TurnOutcome::Completed)
        .await;

    // Steady-state turn with no file changes returns None.
    assert!(
        injector
            .prepare_prompt_prefix(&chat_id, &ws_id, "Follow up")
            .await
            .is_none()
    );

    // Owner updates MEMORY.md -> baseline advances and next turn gets an incremental update.
    let owner_entry = stack
        .service
        .save_owner_memory(
            created.bot.id.clone(),
            "# Memory\n\n- Prefers dark theme\n- Uses pnpm on Windows\n".to_string(),
        )
        .await
        .expect("owner memory save")
        .expect("history entry created");
    assert_eq!(owner_entry.author_type, BotActorType::Owner);

    let incremental = injector
        .prepare_prompt_prefix(&chat_id, &ws_id, "Check theme")
        .await
        .expect("incremental memory update");
    assert!(incremental.contains("[NiuMaDev Bot Context Update]"));
    assert!(incremental.contains("- Prefers dark theme"));
    injector
        .on_turn_finished(&chat_id, &ws_id, TurnOutcome::Completed)
        .await;

    // 2. Simulate unauthorized deletion by model during a turn, then emit HostEvent::TurnSettled.
    let home_dir: PathBuf = stack
        .service
        .bot_home_dir(&created.bot.slug)
        .expect("home dir");

    atomic_write_text(
        &home_dir.join(MEMORY_FILE_NAME),
        "# Memory\n\n- Prefers dark theme\n- Learned CI runs on GitHub\n",
    )
    .expect("simulate model edit");

    stack
        .chat_runtime
        .host_events()
        .emit(HostEvent::TurnSettled {
            chat_id: chat_id.clone(),
            workspace_id: ws_id.clone(),
            outcome: TurnOutcome::Completed,
            assistant_text: "Done".to_string(),
            correlation_id: None,
        });

    // Wait for actor to reconcile MEMORY.md and clear first_run.
    let reconciled_ok = wait_until(40, 25, || async {
        let files = stack
            .service
            .read_home_files(created.bot.id.clone())
            .await
            .expect("read home");

        let refreshed_bot = stack.service.catalog_snapshot().bots[0].bot.clone();

        files.memory.contains("- Uses pnpm on Windows")
            && files.memory.contains("- Learned CI runs on GitHub")
            && !refreshed_bot.first_run
    })
    .await;

    assert!(
        reconciled_ok,
        "TurnSettled should restore deleted line, keep added line, and clear first_run"
    );

    // Next turn receives the Memory Guard restoration receipt.
    let receipt_prefix = injector
        .prepare_prompt_prefix(&chat_id, &ws_id, "Next task")
        .await
        .expect("restored memory receipt");
    assert!(receipt_prefix.contains("[NiuMaDev Memory Guard]"));
    assert!(receipt_prefix.contains("- Uses pnpm on Windows"));
    injector
        .on_turn_finished(&chat_id, &ws_id, TurnOutcome::Completed)
        .await;

    // 3. Call `bot_memory_forget` through the real loopback BuiltinMcpServer!
    let std_ep = stack.issue_grant(&ChatId::from("chat-std"), &home_dir, None);

    let normal_ep = stack.issue_grant(
        &chat_id,
        &home_dir,
        Some(BotMcpContext {
            bot_id: created.bot.id.clone(),
            mode: BotSessionMode::Normal,
            is_worker_session: false,
        }),
    );

    let ro_ep = stack.issue_grant(
        &ChatId::from("chat-ro"),
        &home_dir,
        Some(BotMcpContext {
            bot_id: created.bot.id.clone(),
            mode: BotSessionMode::ReadOnly,
            is_worker_session: false,
        }),
    );

    let list_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list",
        "params": {}
    });

    let tool_names = |resp: &Value| -> Vec<String> {
        resp["result"]["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .filter_map(|t| t["name"].as_str().map(str::to_string))
            .collect()
    };

    let std_tools = post_mcp_loopback_request(&std_ep.url, &std_ep.token, &list_req)
        .await
        .expect("std list");
    assert_eq!(tool_names(&std_tools), vec![HTML_RENDER_TOOL_NAME]);
    let ro_tools = post_mcp_loopback_request(&ro_ep.url, &ro_ep.token, &list_req)
        .await
        .expect("ro list");

    assert_eq!(
        tool_names(&ro_tools),
        vec![
            HTML_RENDER_TOOL_NAME,
            BOT_ITEM_LIST_TOOL_NAME,
            BOT_ITEM_SHOW_TOOL_NAME,
            BOT_AUTOMATION_LIST_TOOL_NAME,
        ]
    );

    let normal_tools = post_mcp_loopback_request(&normal_ep.url, &normal_ep.token, &list_req)
        .await
        .expect("normal list");

    assert_eq!(
        tool_names(&normal_tools),
        vec![
            HTML_RENDER_TOOL_NAME,
            BOT_ITEM_LIST_TOOL_NAME,
            BOT_ITEM_SHOW_TOOL_NAME,
            BOT_AUTOMATION_LIST_TOOL_NAME,
            BOT_MEMORY_FORGET_TOOL_NAME,
            BOT_ITEM_ADD_TOOL_NAME,
            BOT_ITEM_UPDATE_TOOL_NAME,
            BOT_AUTOMATION_CREATE_TOOL_NAME,
            BOT_AUTOMATION_UPDATE_TOOL_NAME,
        ]
    );

    let forget_resp = call_mcp_tool(
        &normal_ep,
        2,
        BOT_MEMORY_FORGET_TOOL_NAME,
        json!({ "entry": "Uses pnpm on Windows" }),
    )
    .await;

    assert_eq!(
        forget_resp["result"]["structuredContent"]["removed"],
        json!(true)
    );
    let history_id = forget_resp["result"]["structuredContent"]["historyEntryId"]
        .as_i64()
        .expect("history id");

    let after_forget = stack
        .service
        .read_home_files(created.bot.id.clone())
        .await
        .expect("read after forget");
    assert!(!after_forget.memory.contains("Uses pnpm on Windows"));

    // 4. Undo the forget history entry -> restores the forgotten line and appends Undo audit row.
    let undo_entry = stack
        .service
        .undo_memory_history(created.bot.id.clone(), history_id)
        .await
        .expect("undo forget");
    assert!(undo_entry.summary.starts_with("Undo:"));

    let after_undo = stack
        .service
        .read_home_files(created.bot.id.clone())
        .await
        .expect("read after undo");
    assert!(after_undo.memory.contains("- Uses pnpm on Windows"));

    let history = stack
        .service
        .list_memory_history(created.bot.id.clone(), 20)
        .await
        .expect("list history");
    assert!(history.len() >= 3);

    // 5. Save SOUL.md and update Bot name -> refreshes specialty_preview & managed AGENTS.md.
    stack
        .service
        .save_soul(
            created.bot.id.clone(),
            "# Scout\n\nReviews pull requests and monitors builds.\n".to_string(),
        )
        .await
        .expect("save soul");

    let updated_summary = stack
        .service
        .update_bot(
            created.bot.id.clone(),
            BotRecordPatch {
                name: Some("CI Scout".to_string()),
                ..BotRecordPatch::default()
            },
        )
        .await
        .expect("rename bot");
    assert_eq!(updated_summary.bot.name, "CI Scout");
    assert_eq!(
        updated_summary.specialty_preview.as_deref(),
        Some("Reviews pull requests and monitors builds.")
    );

    let agents_md = fs::read_to_string(home_dir.join(AGENTS_FILE_NAME)).expect("read AGENTS.md");
    assert!(agents_md.contains("# CI Scout"));

    // 6. Delete bot with `remove_home_dir = true`.
    stack
        .service
        .delete_bot(created.bot.id.clone(), true)
        .await
        .expect("delete bot");

    assert!(stack.service.catalog_snapshot().bots.is_empty());
    assert!(!home_dir.exists());
    stack.shutdown().await;
}

#[test]
fn item_validation_and_option_sanitization() {
    assert!(validate_item_create("   ", BotItemStatus::Planned, None).is_err());
    assert!(validate_item_create("Deploy", BotItemStatus::NeedsYou, None).is_err());

    let sanitized = sanitize_item_question(BotItemQuestion {
        ask: "  Ship release?  ".to_string(),
        options: vec![
            " Yes ".to_string(),
            "".to_string(),
            "yes".to_string(),
            "No".to_string(),
        ],
        answered_text: None,
        answered_at_ms: None,
    })
    .expect("valid question");
    assert_eq!(sanitized.ask, "Ship release?");
    assert_eq!(sanitized.options, vec!["Yes", "No"]);
}

#[tokio::test]
async fn bot_items_mcp_optimistic_lock_attention_and_answer_wakeup_e2e() {
    let stack = TestBotStack::start().await;
    let created = stack
        .create_bot("Scout", Some("Handles release checks."), None)
        .await;
    let bot_id = created.bot.id.clone();

    let home_dir = stack
        .service
        .bot_home_dir(&created.bot.slug)
        .expect("home dir");
    let chat_id = ChatId::from("chat-bot-items-live");

    // Seed a live chat belonging to this bot so answering a `NeedsYou` card wakes it directly.
    let (chat_record, provider) = stack
        .seed_chat(
            &chat_id,
            &created.bot.workspace_id,
            &home_dir,
            "Scout Home",
            false,
            0,
        )
        .await;

    let dormant_active = stack
        .chat_runtime
        .register_new_local_chat(chat_record, &provider);

    let submissions = Arc::new(Mutex::new(Vec::new()));
    let prompt_notify = Arc::new(Notify::new());
    let submissions_cb = Arc::clone(&submissions);
    let notify_cb = Arc::clone(&prompt_notify);

    let (scripted, events_rx, _handle) = ScriptedAgentClient::builder()
        .default_turn(move |submission| {
            submissions_cb.lock().push(submission.text);
            notify_cb.notify_one();
            TurnScript::Reply("Resuming task".to_string())
        })
        .build();
    let mock_client: SharedAgentClient = Arc::new(scripted);

    dormant_active
        .attach_client(
            ExternalChatId::from("ext-bot-items"),
            ClientCapabilities::default(),
            mock_client,
            events_rx,
        )
        .await;

    let normal_ep = stack.issue_grant(
        &chat_id,
        &home_dir,
        Some(BotMcpContext {
            bot_id: bot_id.clone(),
            mode: BotSessionMode::Normal,
            is_worker_session: false,
        }),
    );

    let ro_ep = stack.issue_grant(
        &ChatId::from("chat-ro-items"),
        &home_dir,
        Some(BotMcpContext {
            bot_id: bot_id.clone(),
            mode: BotSessionMode::ReadOnly,
            is_worker_session: false,
        }),
    );

    let mut host_events_rx = stack.chat_runtime.subscribe_host_events();

    // 1. Add item via MCP `bot_item_add`.
    let add_resp = call_mcp_tool(
        &normal_ep,
        10,
        BOT_ITEM_ADD_TOOL_NAME,
        json!({
            "title": "Cut v2.0 release",
            "description": "Verify changelog and tag.",
            "status": "working",
            "links": [
                { "link_type": "pr", "target": "https://example.com/pr/42", "label": "PR #42" }
            ]
        }),
    )
    .await;

    assert_ne!(add_resp["result"]["isError"], json!(true));
    assert_eq!(add_resp["result"]["structuredContent"]["number"], json!(1));
    assert_eq!(add_resp["result"]["structuredContent"]["version"], json!(1));

    // ReadOnly session can list/show, but cannot add or update.
    let ro_list = call_mcp_tool(&ro_ep, 11, BOT_ITEM_LIST_TOOL_NAME, json!({})).await;
    assert_eq!(ro_list["result"]["structuredContent"]["count"], json!(1));

    let ro_add = call_mcp_tool(
        &ro_ep,
        12,
        BOT_ITEM_ADD_TOOL_NAME,
        json!({ "title": "Should fail" }),
    )
    .await;
    assert_eq!(ro_add["result"]["isError"], json!(true));

    // 2. Move item #1 to `needs_you` with `ask` + `options` -> emits HostAttentionType::QuestionAsked!
    let ask_resp = call_mcp_tool(
        &normal_ep,
        13,
        BOT_ITEM_UPDATE_TOOL_NAME,
        json!({
            "number": 1,
            "expected_version": 1,
            "status": "needs_you",
            "ask": "Approve tagging v2.0.0?",
            "options": ["Approve", "Hold"]
        }),
    )
    .await;
    assert_ne!(ask_resp["result"]["isError"], json!(true));
    assert_eq!(ask_resp["result"]["structuredContent"]["version"], json!(2));

    let attention = timeout(Duration::from_secs(2), async {
        loop {
            match host_events_rx.recv().await {
                Ok(HostEvent::Attention(ev)) if ev.ty == HostAttentionType::QuestionAsked => {
                    return ev;
                }
                Ok(_) => continue,
                Err(_) => panic!("host event bus closed"),
            }
        }
    })
    .await
    .expect("needs_you should emit QuestionAsked attention");

    assert_eq!(attention.chat_id, chat_id);
    assert!(attention.title.contains("[Scout]"));
    assert_eq!(attention.body, "Approve tagging v2.0.0?");
    assert_eq!(stack.service.catalog_snapshot().bots[0].needs_you_count, 1);

    // 3. Stale `expected_version` fails with conflict error via MCP and direct service call.
    let stale_resp = call_mcp_tool(
        &normal_ep,
        14,
        BOT_ITEM_UPDATE_TOOL_NAME,
        json!({ "number": 1, "expected_version": 1, "comment": "stale comment" }),
    )
    .await;
    assert_eq!(stale_resp["result"]["isError"], json!(true));

    let direct_conflict = stack
        .service
        .update_item(UpdateBotItemRequest {
            item_ref: BotItemRef::Number {
                bot_id: bot_id.clone(),
                number: 1,
            },
            expected_version: Some(1),
            title: None,
            description: None,
            done_means: None,
            status: None,
            wait_note: FieldPatch::Unchanged,
            question: FieldPatch::Unchanged,
            append_links: vec![BotItemLink {
                link_type: BotItemLinkType::Url,
                target: "https://example.com".to_string(),
                label: None,
            }],
            comment: None,
            actor_type: BotActorType::Owner,
        })
        .await;
    assert!(matches!(direct_conflict, Err(BotError::Conflict(_))));

    // Adding a comment to an already-`needs_you` item with unchanged question must NOT duplicate attention.
    let comment_resp = call_mcp_tool(
        &normal_ep,
        15,
        BOT_ITEM_UPDATE_TOOL_NAME,
        json!({ "number": 1, "expected_version": 2, "comment": "All CI checks passed." }),
    )
    .await;

    assert_eq!(
        comment_resp["result"]["structuredContent"]["version"],
        json!(3)
    );

    let duplicate_attention = timeout(Duration::from_millis(120), async {
        loop {
            match host_events_rx.recv().await {
                Ok(HostEvent::Attention(ev)) if ev.ty == HostAttentionType::QuestionAsked => {
                    return Some(ev);
                }
                Ok(_) => continue,
                Err(_) => return None,
            }
        }
    })
    .await;

    assert!(
        duplicate_attention.is_err(),
        "comment on already-needs_you item must not re-emit push attention"
    );

    // 4. Owner answers the `NeedsYou` card -> status returns to Working, badge drops to 0, live chat wakes up!
    let answer_res = stack
        .service
        .answer_item(
            BotItemRef::Number {
                bot_id: bot_id.clone(),
                number: 1,
            },
            "Approve".to_string(),
            Some(3),
        )
        .await
        .expect("answer item");

    assert_eq!(answer_res.item.status, BotItemStatus::Working);
    assert_eq!(answer_res.item.version, 4);
    assert_eq!(answer_res.wake_chat_id.as_ref(), Some(&chat_id));
    assert!(answer_res.woke_live_chat);
    assert_eq!(stack.service.catalog_snapshot().bots[0].needs_you_count, 0);

    timeout(Duration::from_secs(2), prompt_notify.notified())
        .await
        .expect("live bot chat should receive wake-up prompt");

    {
        let sent = submissions.lock();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("Answer to Bot Item #1"));
        assert!(sent[0].contains("Approve"));
    }

    // 5. Inspect full timeline via `bot_item_show`.
    let show_resp =
        call_mcp_tool(&ro_ep, 16, BOT_ITEM_SHOW_TOOL_NAME, json!({ "number": 1 })).await;

    let events = show_resp["result"]["structuredContent"]["events"]
        .as_array()
        .expect("events array");

    assert!(
        events
            .iter()
            .any(|ev| ev["eventType"] == json!(BotItemEventType::Asked.as_str()))
    );
    assert!(
        events
            .iter()
            .any(|ev| ev["eventType"] == json!(BotItemEventType::Answered.as_str()))
    );

    // 6. Answering an item linked to a dormant chat queues a context note onto `BotTurnContext`.
    let dormant_chat_id = ChatId::from("chat-dormant-bot");

    let _ = stack
        .seed_chat(
            &dormant_chat_id,
            &created.bot.workspace_id,
            &home_dir,
            "Dormant Bot Chat",
            true,
            1,
        )
        .await;

    let item2 = stack
        .service
        .create_item(CreateBotItemRequest {
            bot_id: bot_id.clone(),
            origin_chat_id: Some(dormant_chat_id.clone()),
            title: "Rotate staging cert".to_string(),
            description: String::new(),
            done_means: String::new(),
            status: BotItemStatus::NeedsYou,
            wait_note: None,
            question: Some(BotItemQuestion {
                ask: "Proceed with staging rotation?".to_string(),
                options: vec!["Go".to_string()],
                answered_text: None,
                answered_at_ms: None,
            }),
            links: Vec::new(),
            actor_type: BotActorType::Bot,
        })
        .await
        .expect("create dormant item");

    let dormant_answer = stack
        .service
        .answer_item(BotItemRef::Id(item2.id), "Go".to_string(), Some(1))
        .await
        .expect("answer dormant item");
    assert!(!dormant_answer.woke_live_chat);
    assert_eq!(dormant_answer.wake_chat_id.as_ref(), Some(&dormant_chat_id));

    let next_prefix = stack
        .service
        .turn_context()
        .prepare_prompt_prefix(&dormant_chat_id, &created.bot.workspace_id, "Continue")
        .await
        .expect("dormant chat prefix includes queued answer note");
    assert!(next_prefix.contains("Owner answered Bot Item #2"));
    assert!(next_prefix.contains("Answer: Go"));
    stack.shutdown().await;
}

#[test]
fn schedule_cron_presets_once_leap_year_and_deterministic_jitter() {
    assert!(parse_schedule_timezone(None).is_ok());
    assert!(parse_schedule_timezone(Some("UTC")).is_ok());
    assert!(parse_schedule_timezone(Some("+08:00")).is_ok());
    assert!(parse_schedule_timezone(Some("-0530")).is_ok());
    assert!(parse_schedule_timezone(Some("Mars/Olympus")).is_err());

    // Strict 5-field cron rejects 6-field sub-minute schedules.
    assert!(
        validate_schedule(
            &BotAutomationSchedule::Cron {
                expression: "*/5 * * * * *".to_string()
            },
            Some("UTC")
        )
        .is_err()
    );

    assert!(validate_schedule(&BotAutomationSchedule::Hourly { minute: 60 }, None).is_err());
    assert!(
        validate_schedule(
            &BotAutomationSchedule::Weekly {
                day_of_week: 7,
                hour: 9,
                minute: 0
            },
            None
        )
        .is_err()
    );

    // Leap year boundary: 2026-01-15 -> next Feb 29 at 09:00 UTC is 2028-02-29 09:00 UTC (+ jitter).
    let auto_id = BotAutomationId::from("auto-leap");

    let after_ms = Utc
        .with_ymd_and_hms(2026, 1, 15, 0, 0, 0)
        .single()
        .expect("valid dt")
        .timestamp_millis() as u64;

    let expected_base = Utc
        .with_ymd_and_hms(2028, 2, 29, 9, 0, 0)
        .single()
        .expect("leap dt")
        .timestamp_millis() as u64;

    let leap_sched = BotAutomationSchedule::Cron {
        expression: "0 9 29 2 *".to_string(),
    };
    let next_leap = compute_next_run_at_ms(&auto_id, &leap_sched, Some("UTC"), after_ms)
        .expect("compute leap")
        .expect("some leap occurrence");
    let jitter = next_leap.saturating_sub(expected_base);
    assert!(jitter <= MAX_JITTER_SECS * 1000);
    assert_eq!(jitter % 1000, 0);

    // Deterministic jitter stays identical across repeated calculations.
    let next_leap_again = compute_next_run_at_ms(&auto_id, &leap_sched, Some("UTC"), after_ms)
        .expect("compute leap again")
        .expect("some");
    assert_eq!(next_leap, next_leap_again);

    // Frequent schedules (< 15m interval) and Once reminders use 0 jitter.
    let fast_sched = BotAutomationSchedule::Cron {
        expression: "*/5 * * * *".to_string(),
    };
    let fast_jitter =
        compute_deterministic_jitter_ms(&auto_id, &fast_sched, 1_000_000, Some(1_300_000));
    assert_eq!(fast_jitter, 0);

    let once_sched = BotAutomationSchedule::Once {
        run_at_ms: after_ms + 60_000,
    };
    assert_eq!(
        compute_next_run_at_ms(&auto_id, &once_sched, Some("UTC"), after_ms).expect("once future"),
        Some(after_ms + 60_000)
    );
    assert_eq!(
        compute_next_run_at_ms(&auto_id, &once_sched, Some("UTC"), after_ms + 60_000)
            .expect("once elapsed"),
        None
    );

    assert_eq!(
        describe_schedule(&BotAutomationSchedule::Weekdays {
            hour: 8,
            minute: 30
        }),
        "Weekdays at 08:30"
    );
}

#[tokio::test]
async fn precheck_runner_handles_pass_fail_tail_truncation_and_timeout_kill() {
    let dir = TempDir::new().expect("temp dir");

    let ok_res = run_precheck(
        &BotAutomationPrecheck {
            command: "echo precheck-ready".to_string(),
            timeout_secs: 10,
            cwd: None,
            mode: BotScriptMode::ExitCode,
        },
        dir.path(),
    )
    .await;
    assert!(precheck_passed(&ok_res));
    assert!(ok_res.stdout.contains("precheck-ready"));

    let fail_res = run_precheck(
        &BotAutomationPrecheck {
            command: "exit 3".to_string(),
            timeout_secs: 10,
            cwd: None,
            mode: BotScriptMode::ExitCode,
        },
        dir.path(),
    )
    .await;
    assert!(!precheck_passed(&fail_res));
    assert_eq!(fail_res.exit_code, Some(3));

    // Produce > 8 KiB of stdout via a temp file to verify bounded tail capture cleanly.
    let big_file = dir.path().join("big.txt");
    fs::write(&big_file, format!("{}TAIL_MARKER\n", "A".repeat(12_000))).expect("write big file");

    let big_cmd = if cfg!(windows) {
        "type big.txt"
    } else {
        "cat big.txt"
    };

    let trunc_res = run_precheck(
        &BotAutomationPrecheck {
            command: big_cmd.to_string(),
            timeout_secs: 15,
            cwd: None,
            mode: BotScriptMode::ExitCode,
        },
        dir.path(),
    )
    .await;

    assert!(precheck_passed(&trunc_res));
    assert!(trunc_res.truncated);
    assert!(trunc_res.stdout.len() <= MAX_PRECHECK_OUTPUT_BYTES);
    assert!(trunc_res.stdout.contains("TAIL_MARKER"));

    // Timeout kills a long-running precheck command promptly.
    let sleep_cmd = if cfg!(windows) {
        "ping -n 10 127.0.0.1 >nul"
    } else {
        "sleep 10"
    };

    let timeout_res = run_precheck(
        &BotAutomationPrecheck {
            command: sleep_cmd.to_string(),
            timeout_secs: 1,
            cwd: None,
            mode: BotScriptMode::ExitCode,
        },
        dir.path(),
    )
    .await;
    assert!(!precheck_passed(&timeout_res));
    assert!(timeout_res.timed_out);
}

struct ManualClock(AtomicU64);

impl ManualClock {
    fn new(now: u64) -> Self {
        Self(AtomicU64::new(now))
    }

    fn set(&self, now: u64) {
        self.0.store(now, Ordering::Release);
    }
}

impl SchedulerClock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
}

struct TogglePrecheckRunner {
    should_pass: AtomicBool,
}

impl AutomationPrecheckRunner for TogglePrecheckRunner {
    fn run<'a>(
        &'a self,
        precheck: &'a BotAutomationPrecheck,
        _cwd: &'a Path,
    ) -> BoxFuture<'a, BotAutomationPrecheckResult> {
        let pass = self.should_pass.load(Ordering::Acquire);
        let command = precheck.command.clone();

        Box::pin(async move {
            BotAutomationPrecheckResult {
                command,
                exit_code: Some(if pass { 0 } else { 1 }),
                timed_out: false,
                duration_ms: 5,
                stdout: if pass {
                    "changes detected".to_string()
                } else {
                    String::new()
                },
                stderr: String::new(),
                truncated: false,
                error: None,
            }
        })
    }
}

struct DispatchedAutomationRun {
    chat_id: ChatId,
    correlation_id: String,
}

struct MockAutomationDispatcher {
    dispatched: Arc<Mutex<Vec<DispatchedAutomationRun>>>,
    notify: Arc<Notify>,
}

impl AutomationRunDispatcher for MockAutomationDispatcher {
    fn dispatch<'a>(
        &'a self,
        _bot: &'a BotRecord,
        _automation: &'a BotAutomationRecord,
        run: &'a BotAutomationRunRecord,
        _precheck: Option<&'a BotAutomationPrecheckResult>,
        correlation_id: &'a str,
    ) -> BoxFuture<'a, BotResult<ChatId>> {
        let dispatched = Arc::clone(&self.dispatched);
        let notify = Arc::clone(&self.notify);
        let run_id = run.id.clone();
        let correlation_id = correlation_id.to_string();

        Box::pin(async move {
            let chat_id = ChatId::from(format!("chat-run-{}", run_id.as_str()));

            dispatched.lock().push(DispatchedAutomationRun {
                chat_id: chat_id.clone(),
                correlation_id,
            });
            notify.notify_one();

            Ok(chat_id)
        })
    }
}

#[tokio::test]
async fn scheduler_precheck_run_now_serial_lane_catch_up_once_paused_and_mcp_e2e() {
    let stack = TestBotStack::start().await;
    let created = stack
        .create_bot("CronBot", Some("Runs scheduled audits."), None)
        .await;
    let bot_id = created.bot.id.clone();

    let ws_id = created.bot.workspace_id.clone();
    let base_now = 1_767_225_600_000u64; // 2026-01-01 00:00:00 UTC

    let clock = Arc::new(ManualClock::new(base_now));
    let precheck_runner = Arc::new(TogglePrecheckRunner {
        should_pass: AtomicBool::new(false),
    });
    let dispatched = Arc::new(Mutex::new(Vec::new()));
    let dispatch_notify = Arc::new(Notify::new());
    let dispatcher = Arc::new(MockAutomationDispatcher {
        dispatched: Arc::clone(&dispatched),
        notify: Arc::clone(&dispatch_notify),
    });

    // Seed 3 automations directly with controlled `next_run_at_ms` relative to `base_now` BEFORE
    // starting scheduler so startup recovery covers:
    //  a) leftover Running run -> Failed("Interrupted by host restart")
    //  b) overdue within grace (5 min overdue, grace 30 min) -> ONE CatchUp run (precheck fails -> SkippedPrecheck)
    //  c) overdue beyond grace (60 min overdue, grace 10 min) -> Failed("Missed scheduled run beyond grace window")
    let auto_catchup_id = BotAutomationId::from("auto-catchup");
    let auto_missed_id = BotAutomationId::from("auto-missed");
    let auto_once_id = BotAutomationId::from("auto-once");

    let auto_catchup = sample_automation(
        &auto_catchup_id,
        &bot_id,
        "Catch-up Check",
        "Check repo",
        BotAutomationSchedule::Hourly { minute: 0 },
        Some(BotAutomationPrecheck {
            command: "git status".to_string(),
            timeout_secs: 30,
            cwd: None,
            mode: BotScriptMode::ExitCode,
        }),
        30 * 60 * 1000,
        base_now - 5 * 60 * 1000,
        base_now - 3_600_000,
    );

    let auto_missed = sample_automation(
        &auto_missed_id,
        &bot_id,
        "Expired Catch-up",
        "Expired task",
        BotAutomationSchedule::Daily { hour: 0, minute: 0 },
        None,
        10 * 60 * 1000,
        base_now - 60 * 60 * 1000,
        base_now - 7_200_000,
    );

    let auto_once = sample_automation(
        &auto_once_id,
        &bot_id,
        "One-shot Reminder",
        "Remind me to ship",
        BotAutomationSchedule::Once {
            run_at_ms: base_now + 60_000,
        },
        None,
        30 * 60 * 1000,
        base_now + 60_000,
        base_now,
    );

    let stale_run = BotAutomationRunRecord {
        id: BotAutomationRunId::from("run-stale-interrupted"),
        automation_id: auto_missed_id.clone(),
        bot_id: bot_id.clone(),
        trigger_type: BotAutomationTriggerType::Scheduled,
        status: BotAutomationRunStatus::Running,
        scheduled_for_ms: base_now - 90_000,
        started_at_ms: Some(base_now - 90_000),
        finished_at_ms: None,
        chat_id: None,
        precheck: None,
        item_runs: Vec::new(),
        script_errors: Vec::new(),
        summary_text: None,
        error_text: None,
        created_at_ms: base_now - 90_000,
    };

    {
        let a1 = auto_catchup.clone();
        let a2 = auto_missed.clone();
        let a3 = auto_once.clone();
        let sr = stale_run.clone();

        stack
            .db
            .write(move |db| {
                db.upsert_bot_automation(&a1)?;
                db.upsert_bot_automation(&a2)?;
                db.upsert_bot_automation(&a3)?;
                db.create_bot_automation_run(&sr, DEFAULT_BOT_AUTOMATION_RUNS_RETENTION)?;
                Ok(())
            })
            .await
            .expect("seed automations");
    }

    let scheduler = AutomationSchedulerService::start(AutomationSchedulerConfig {
        db: stack.db.clone(),
        chat_runtime: Arc::clone(&stack.chat_runtime),
        bot_service: stack.service.clone(),
        tick_interval: Duration::from_secs(3600),
        clock: Some(Arc::clone(&clock) as Arc<dyn SchedulerClock>),
        precheck_runner: Some(Arc::clone(&precheck_runner) as Arc<dyn AutomationPrecheckRunner>),
        dispatcher: Some(Arc::clone(&dispatcher) as Arc<dyn AutomationRunDispatcher>),
        pipeline_executor: None,
    })
    .await
    .expect("start scheduler");

    // Wait briefly for the catch-up precheck worker task to settle as SkippedPrecheck.
    let catchup_skipped = wait_until(40, 20, || async {
        stack
            .service
            .list_automation_runs(auto_catchup_id.clone(), 10)
            .await
            .expect("list catchup runs")
            .iter()
            .any(|r| r.status == BotAutomationRunStatus::SkippedPrecheck)
    })
    .await;

    assert!(
        catchup_skipped,
        "catch-up within grace with failing precheck should record SkippedPrecheck"
    );
    assert!(dispatched.lock().is_empty());

    // Verify stale run was marked Failed on startup AND expired catch-up was marked Failed.
    let missed_runs = stack
        .service
        .list_automation_runs(auto_missed_id.clone(), 10)
        .await
        .expect("list missed runs");

    assert!(missed_runs.iter().any(|r| {
        r.id == stale_run.id
            && r.status == BotAutomationRunStatus::Failed
            && r.error_text
                .as_deref()
                .is_some_and(|msg| msg.contains("restart"))
    }));
    assert!(missed_runs.iter().any(|r| {
        r.trigger_type == BotAutomationTriggerType::CatchUp
            && r.status == BotAutomationRunStatus::Failed
            && r.error_text
                .as_deref()
                .is_some_and(|msg| msg.contains("grace"))
    }));

    // Both recovered recurring automations advanced strictly past `base_now`.
    let autos = stack
        .service
        .list_automations(Some(bot_id.clone()), true)
        .await
        .expect("list autos");

    for id in [&auto_catchup_id, &auto_missed_id] {
        let rec = autos.iter().find(|a| &a.id == id).expect("auto exists");
        assert!(rec.next_run_at_ms.is_some_and(|t| t > base_now));
    }

    // 2. Manual `run_now` bypasses the failing precheck and enforces serial lane.
    let manual_run = scheduler
        .run_now(auto_catchup_id.clone())
        .await
        .expect("manual run_now");
    assert_eq!(manual_run.trigger_type, BotAutomationTriggerType::Manual);

    // Concurrent second `run_now` on the same automation is rejected by serial lane.
    let conflict = scheduler.run_now(auto_catchup_id.clone()).await;
    assert!(matches!(conflict, Err(BotError::Conflict(_))));
    timeout(Duration::from_secs(2), dispatch_notify.notified())
        .await
        .expect("manual run dispatched");

    let (run_chat_id, run_corr_id) = {
        let guard = dispatched.lock();
        (guard[0].chat_id.clone(), guard[0].correlation_id.clone())
    };

    // Wait briefly so SchedulerActor handles WorkerOutcome::Dispatched and registers `chat_id`.
    let _ = wait_until(40, 20, || async {
        stack
            .service
            .list_automation_runs(auto_catchup_id.clone(), 10)
            .await
            .expect("runs")
            .iter()
            .any(|r| r.id == manual_run.id && r.chat_id.as_ref() == Some(&run_chat_id))
    })
    .await;

    // Emit TurnSettled -> marks run Succeeded with assistant summary and frees the serial lane.
    stack
        .chat_runtime
        .host_events()
        .emit(HostEvent::TurnSettled {
            chat_id: run_chat_id,
            workspace_id: ws_id.clone(),
            outcome: TurnOutcome::Completed,
            assistant_text: "All 12 checks passed.".to_string(),
            correlation_id: Some(run_corr_id),
        });

    let succeeded = wait_until(40, 20, || async {
        stack
            .service
            .list_automation_runs(auto_catchup_id.clone(), 10)
            .await
            .expect("runs")
            .iter()
            .any(|r| {
                r.id == manual_run.id
                    && r.status == BotAutomationRunStatus::Succeeded
                    && r.summary_text.as_deref() == Some("All 12 checks passed.")
            })
    })
    .await;

    assert!(succeeded, "TurnSettled should complete automation run");

    // 3. Advance clock to trigger Once reminder -> runs once and auto-disables!
    clock.set(base_now + 60_000);
    scheduler.tick_now().await.expect("tick once");
    timeout(Duration::from_secs(2), dispatch_notify.notified())
        .await
        .expect("once reminder dispatched");

    let once_after = stack
        .service
        .list_automations(Some(bot_id.clone()), true)
        .await
        .expect("list autos")
        .into_iter()
        .find(|a| a.id == auto_once_id)
        .expect("once auto");
    assert!(!once_after.enabled);
    assert_eq!(once_after.next_run_at_ms, None);

    // 4. Pause bot -> due recurring automation skips with SkippedUnavailable.
    stack
        .service
        .update_bot(
            bot_id.clone(),
            BotRecordPatch {
                paused: Some(true),
                ..BotRecordPatch::default()
            },
        )
        .await
        .expect("pause bot");

    let next_catchup_due = stack
        .service
        .list_automations(Some(bot_id.clone()), true)
        .await
        .expect("list autos")
        .into_iter()
        .find(|a| a.id == auto_catchup_id)
        .and_then(|a| a.next_run_at_ms)
        .expect("next due");
    clock.set(next_catchup_due + 1_000);
    scheduler.tick_now().await.expect("tick paused");

    let paused_runs = stack
        .service
        .list_automation_runs(auto_catchup_id.clone(), 10)
        .await
        .expect("runs after pause");

    assert!(
        paused_runs
            .iter()
            .any(|r| r.status == BotAutomationRunStatus::SkippedUnavailable)
    );

    // 5. MCP `bot_automation_create` / `bot_automation_list` / `bot_automation_update` + delete!
    let home_dir = stack.service.bot_home_dir(&created.bot.slug).expect("home");

    let normal_ep = stack.issue_grant(
        &ChatId::from("chat-auto-mcp"),
        &home_dir,
        Some(BotMcpContext {
            bot_id: bot_id.clone(),
            mode: BotSessionMode::Normal,
            is_worker_session: false,
        }),
    );

    let mcp_create = call_mcp_tool(
        &normal_ep,
        20,
        BOT_AUTOMATION_CREATE_TOOL_NAME,
        json!({
            "name": "Weekday Standup Digest",
            "prompt": "Summarize open PRs.",
            "schedule": { "type": "weekdays", "hour": 9, "minute": 0 },
            "timezone": "UTC",
            "target_mode": "home_chat"
        }),
    )
    .await;
    assert_ne!(mcp_create["result"]["isError"], json!(true));
    let mcp_auto_id = mcp_create["result"]["structuredContent"]["id"]
        .as_str()
        .expect("auto id")
        .to_string();

    let mcp_list = call_mcp_tool(
        &normal_ep,
        21,
        BOT_AUTOMATION_LIST_TOOL_NAME,
        json!({ "include_disabled": false }),
    )
    .await;

    assert!(
        mcp_list["result"]["structuredContent"]["automations"]
            .as_array()
            .expect("array")
            .iter()
            .any(|a| a["id"] == json!(mcp_auto_id))
    );

    let mcp_pause = call_mcp_tool(
        &normal_ep,
        22,
        BOT_AUTOMATION_UPDATE_TOOL_NAME,
        json!({ "automation_id": mcp_auto_id, "enabled": false }),
    )
    .await;

    assert_eq!(
        mcp_pause["result"]["structuredContent"]["automation"]["enabled"],
        json!(false)
    );

    let mcp_delete = call_mcp_tool(
        &normal_ep,
        23,
        BOT_AUTOMATION_UPDATE_TOOL_NAME,
        json!({ "automation_id": mcp_auto_id, "delete": true }),
    )
    .await;

    assert_eq!(
        mcp_delete["result"]["structuredContent"]["deleted"],
        json!(true)
    );
    scheduler.shutdown().await;
    stack.shutdown().await;
}

#[tokio::test]
async fn bot_item_create_rejects_terminal_statuses_and_answer_requires_needs_you() {
    assert!(validate_item_create("Ship", BotItemStatus::Done, None).is_err());
    assert!(validate_item_create("Drop", BotItemStatus::Canceled, None).is_err());

    let stack = TestBotStack::start().await;
    let created = stack.create_bot("Validator", None, None).await;
    let bot_id = created.bot.id.clone();

    for terminal in [BotItemStatus::Done, BotItemStatus::Canceled] {
        let err = stack
            .service
            .create_item(CreateBotItemRequest {
                bot_id: bot_id.clone(),
                origin_chat_id: None,
                title: "Cannot start closed".to_string(),
                description: String::new(),
                done_means: String::new(),
                status: terminal,
                wait_note: None,
                question: None,
                links: Vec::new(),
                actor_type: BotActorType::Owner,
            })
            .await;

        assert!(
            matches!(err, Err(BotError::InvalidInput(_))),
            "create_item must reject terminal status {terminal:?}"
        );
    }

    let item = stack
        .service
        .create_item(CreateBotItemRequest {
            bot_id: bot_id.clone(),
            origin_chat_id: None,
            title: "Audit metrics".to_string(),
            description: String::new(),
            done_means: String::new(),
            status: BotItemStatus::Planned,
            wait_note: None,
            question: None,
            links: Vec::new(),
            actor_type: BotActorType::Owner,
        })
        .await
        .expect("create planned item");

    // Answering an item not in NeedsYou must fail across open and terminal statuses.
    for status in [
        BotItemStatus::Planned,
        BotItemStatus::Working,
        BotItemStatus::Done,
        BotItemStatus::Canceled,
    ] {
        if status != BotItemStatus::Planned {
            stack
                .service
                .update_item(UpdateBotItemRequest {
                    item_ref: BotItemRef::Id(item.id.clone()),
                    expected_version: None,
                    title: None,
                    description: None,
                    done_means: None,
                    status: Some(status),
                    wait_note: FieldPatch::Unchanged,
                    question: FieldPatch::Unchanged,
                    append_links: Vec::new(),
                    comment: None,
                    actor_type: BotActorType::Owner,
                })
                .await
                .expect("update status");
        }

        let err = stack
            .service
            .answer_item(BotItemRef::Id(item.id.clone()), "Go".to_string(), None)
            .await;
        assert!(
            matches!(err, Err(BotError::InvalidInput(_))),
            "answer_item must reject status {status:?}"
        );

        let detail = stack
            .service
            .get_item_detail(BotItemRef::Id(item.id.clone()))
            .await
            .expect("item detail");
        assert_eq!(detail.item.status, status);
    }

    stack.shutdown().await;
}

#[tokio::test]
async fn dormant_bot_chat_answer_wakes_once_without_double_delivery_and_applies_overrides() {
    let initial_options = vec![
        ChatConfigOption::select(
            "mode",
            "Mode",
            "default",
            vec![
                ConfigSelectOption::new("default", "Default"),
                ConfigSelectOption::new("auto", "Auto"),
            ],
        ),
        ChatConfigOption::select(
            "model",
            "Model",
            "base-model",
            vec![
                ConfigSelectOption::new("base-model", "Base"),
                ConfigSelectOption::new("bot-opus", "Bot Opus"),
            ],
        ),
        ChatConfigOption::select(
            "thought_level",
            "Effort",
            "low",
            vec![
                ConfigSelectOption::new("low", "Low"),
                ConfigSelectOption::new("high", "High"),
            ],
        ),
    ];

    let prompt_notify = Arc::new(Notify::new());
    let prompt_notify_cb = Arc::clone(&prompt_notify);

    let (factory, agent_handle) = ScriptedAgentClient::builder()
        .config_options(initial_options)
        .on_set_config_option(|config_id, value, opts| {
            for opt in opts.iter_mut() {
                if opt.id.eq_ignore_ascii_case(&config_id) {
                    opt.current_value = value.clone();
                }
            }

            Ok(opts.clone())
        })
        .default_turn(move |_submission| {
            prompt_notify_cb.notify_one();
            TurnScript::Reply("Understood, continuing".to_string())
        })
        .build_factory();

    let stack = TestBotStack::start_with_factory(factory).await;

    let created = stack
        .service
        .create_bot(CreateBotInput {
            name: "OverrideBot".to_string(),
            description: Some("Applies overrides on wake".to_string()),
            provider_id: stack.provider_id.clone(),
            model_override: Some("bot-opus".to_string()),
            thought_level_override: Some("high".to_string()),
            permission_mode: Some("auto".to_string()),
            avatar_emoji: None,
            avatar_color: None,
        })
        .await
        .expect("create bot");

    let provider = stack
        .chat_runtime
        .harnesses()
        .default_builtin_providers()
        .into_iter()
        .find(|p| p.id == stack.provider_id)
        .expect("provider");

    let chat_record = stack
        .service
        .create_bot_chat(CreateBotChatRequest {
            bot: created.bot.clone(),
            provider,
            title: Some("OverrideBot".to_string()),
            set_as_home_chat: true,
            mode: BotSessionMode::Normal,
            is_worker_session: false,
            workspace_id_override: None,
            cwd_override: None,
            model_override: None,
            thought_level_override: None,
            permission_mode: None,
            automation_id: None,
            automation_run_id: None,
        })
        .await
        .expect("create bot chat");

    assert_eq!(chat_record.last_model_id.as_deref(), Some("bot-opus"));
    assert_eq!(chat_record.last_thought_level.as_deref(), Some("high"));
    assert_eq!(chat_record.last_mode_id.as_deref(), Some("auto"));
    assert_eq!(
        chat_record
            .backend_meta
            .bot_session
            .as_ref()
            .map(|meta| (&meta.bot_id, meta.is_home_chat)),
        Some((&created.bot.id, true))
    );

    let item = stack
        .service
        .create_item(CreateBotItemRequest {
            bot_id: created.bot.id.clone(),
            origin_chat_id: Some(chat_record.chat_id.clone()),
            title: "Promote canary".to_string(),
            description: String::new(),
            done_means: String::new(),
            status: BotItemStatus::NeedsYou,
            wait_note: None,
            question: Some(BotItemQuestion {
                ask: "Promote canary to 100%?".to_string(),
                options: vec!["Ship".to_string(), "Hold".to_string()],
                answered_text: None,
                answered_at_ms: None,
            }),
            links: Vec::new(),
            actor_type: BotActorType::Bot,
        })
        .await
        .expect("create needs_you item");

    let answer = stack
        .service
        .answer_item(BotItemRef::Id(item.id), "Ship".to_string(), Some(1))
        .await
        .expect("answer dormant item");

    assert!(answer.woke_live_chat);
    assert_eq!(answer.wake_chat_id.as_ref(), Some(&chat_record.chat_id));

    timeout(Duration::from_secs(2), prompt_notify.notified())
        .await
        .expect("dormant chat wake prompt should be submitted");

    let prompts = agent_handle.recorded_prompts();

    assert_eq!(prompts.len(), 1);
    assert!(
        prompts[0]
            .text
            .contains("[Answer to Bot Item #1: Promote canary]"),
        "expected wake prompt in submission: {}",
        prompts[0].text
    );
    assert!(
        !prompts[0].text.contains("[Owner answered Bot Item #1"),
        "dormant wake-up must not inject duplicate pending_chat_note on the same turn: {}",
        prompts[0].text
    );

    assert_eq!(agent_handle.recorded_modes(), vec!["auto".to_string()]);
    assert!(
        agent_handle
            .recorded_config_calls()
            .contains(&("model".to_string(), "bot-opus".to_string()))
    );
    assert!(
        agent_handle
            .recorded_config_calls()
            .contains(&("thought_level".to_string(), "high".to_string()))
    );

    stack.shutdown().await;
}

#[tokio::test]
async fn automation_scheduler_handles_early_turn_settled_and_ignores_unrelated_home_chat_turns() {
    // Part 1: TurnSettled arriving BEFORE WorkerOutcome::Dispatched must settle cleanly and
    // must not be reverted back to Running when WorkerOutcome arrives afterwards.
    struct EarlySettleDispatcher {
        chat_runtime: Arc<ChatRuntime>,
        target_chat_id: ChatId,
    }

    impl AutomationRunDispatcher for EarlySettleDispatcher {
        fn dispatch<'a>(
            &'a self,
            bot: &'a BotRecord,
            _automation: &'a BotAutomationRecord,
            run: &'a BotAutomationRunRecord,
            _precheck: Option<&'a BotAutomationPrecheckResult>,
            correlation_id: &'a str,
        ) -> BoxFuture<'a, BotResult<ChatId>> {
            let bus = self.chat_runtime.host_events();
            let ws_id = bot.workspace_id.clone();
            let chat_id = self.target_chat_id.clone();
            let corr = correlation_id.to_string();

            Box::pin(async move {
                assert_eq!(corr, automation_run_correlation_id(&run.id));

                bus.emit(HostEvent::TurnSettled {
                    chat_id: chat_id.clone(),
                    workspace_id: ws_id,
                    outcome: TurnOutcome::Completed,
                    assistant_text: "Settled before dispatch returned".to_string(),
                    correlation_id: Some(corr),
                });

                sleep(Duration::from_millis(50)).await;

                Ok(chat_id)
            })
        }
    }

    let stack_early = TestBotStack::start().await;
    let bot_early = stack_early.create_bot("EarlyBot", None, None).await;
    let early_home_dir = stack_early
        .service
        .bot_home_dir(&bot_early.bot.slug)
        .expect("early home dir");
    let early_chat_id = ChatId::from("chat-early-persisted");

    let _ = stack_early
        .seed_chat(
            &early_chat_id,
            &bot_early.bot.workspace_id,
            &early_home_dir,
            "Early Chat",
            false,
            0,
        )
        .await;

    let early_auto = stack_early
        .service
        .create_automation(CreateBotAutomationRequest {
            bot_id: bot_early.bot.id.clone(),
            name: "Fast Job".to_string(),
            prompt: "Run fast check".to_string(),
            schedule: BotAutomationSchedule::Hourly { minute: 0 },
            timezone: Some("UTC".to_string()),
            target_mode: BotAutomationTargetMode::NewChat,
            precheck: None,
            pipeline: None,
            enabled: true,
            missed_run_grace_ms: None,
        })
        .await
        .expect("create automation");

    let early_scheduler = AutomationSchedulerService::start(AutomationSchedulerConfig {
        db: stack_early.db.clone(),
        chat_runtime: Arc::clone(&stack_early.chat_runtime),
        bot_service: stack_early.service.clone(),
        tick_interval: Duration::from_secs(3600),
        clock: None,
        precheck_runner: None,
        dispatcher: Some(Arc::new(EarlySettleDispatcher {
            chat_runtime: Arc::clone(&stack_early.chat_runtime),
            target_chat_id: early_chat_id.clone(),
        })),
        pipeline_executor: None,
    })
    .await
    .expect("start early scheduler");

    let run1 = early_scheduler
        .run_now(early_auto.id.clone())
        .await
        .expect("run fast job");

    // Wait past the 50ms post-settle delay so WorkerOutcome::Dispatched has also been processed.
    sleep(Duration::from_millis(120)).await;

    let settled_early = wait_until(40, 20, || async {
        stack_early
            .service
            .list_automation_runs(early_auto.id.clone(), 5)
            .await
            .expect("list runs")
            .iter()
            .any(|r| {
                r.id == run1.id
                    && r.status == BotAutomationRunStatus::Succeeded
                    && r.chat_id.as_ref() == Some(&early_chat_id)
                    && r.summary_text.as_deref() == Some("Settled before dispatch returned")
            })
    })
    .await;

    assert!(
        settled_early,
        "early TurnSettled must complete run and stay Succeeded after WorkerOutcome::Dispatched"
    );

    // Serial lane must be freed so a second run can launch immediately.
    let run2 = early_scheduler
        .run_now(early_auto.id.clone())
        .await
        .expect("second run after early settle must not hit serial lane conflict");
    assert_ne!(run1.id, run2.id);

    early_scheduler.shutdown().await;
    stack_early.shutdown().await;

    // Part 2: Real ChatRuntimeAutomationDispatcher with HomeChat busy on an unrelated user turn.
    // The user turn settling must NOT steal completion of the queued automation run, and newly
    // created automation chats must persist and apply bot overrides.
    let initial_options = vec![
        ChatConfigOption::select(
            "mode",
            "Mode",
            "default",
            vec![
                ConfigSelectOption::new("default", "Default"),
                ConfigSelectOption::new("auto", "Auto"),
            ],
        ),
        ChatConfigOption::select(
            "model",
            "Model",
            "base-model",
            vec![
                ConfigSelectOption::new("base-model", "Base"),
                ConfigSelectOption::new("auto-sonnet", "Auto Sonnet"),
            ],
        ),
        ChatConfigOption::select(
            "thought_level",
            "Effort",
            "low",
            vec![
                ConfigSelectOption::new("low", "Low"),
                ConfigSelectOption::new("medium", "Medium"),
            ],
        ),
    ];

    let (factory, agent_handle) = ScriptedAgentClient::builder()
        .config_options(initial_options)
        .on_set_config_option(|config_id, value, opts| {
            for opt in opts.iter_mut() {
                if opt.id.eq_ignore_ascii_case(&config_id) {
                    opt.current_value = value.clone();
                }
            }

            Ok(opts.clone())
        })
        .on_next_turn(TurnScript::HoldUntilLatch {
            on_start: vec![ClientEvent::main_transcript(
                TranscriptEvent::AssistantTextDelta("User chat reply".to_string()),
            )],
        })
        .on_next_turn(TurnScript::HoldUntilLatch {
            on_start: vec![ClientEvent::main_transcript(
                TranscriptEvent::AssistantTextDelta("Automation audit done".to_string()),
            )],
        })
        .build_factory();

    let stack = TestBotStack::start_with_factory(factory).await;

    let bot = stack
        .service
        .create_bot(CreateBotInput {
            name: "HomeCronBot".to_string(),
            description: None,
            provider_id: stack.provider_id.clone(),
            model_override: Some("auto-sonnet".to_string()),
            thought_level_override: Some("medium".to_string()),
            permission_mode: Some("auto".to_string()),
            avatar_emoji: None,
            avatar_color: None,
        })
        .await
        .expect("create bot");

    let provider = stack
        .chat_runtime
        .harnesses()
        .default_builtin_providers()
        .into_iter()
        .find(|p| p.id == stack.provider_id)
        .expect("provider");

    let home_chat = stack
        .service
        .create_bot_chat(CreateBotChatRequest {
            bot: bot.bot.clone(),
            provider,
            title: Some("HomeCronBot".to_string()),
            set_as_home_chat: true,
            mode: BotSessionMode::Normal,
            is_worker_session: false,
            workspace_id_override: None,
            cwd_override: None,
            model_override: None,
            thought_level_override: None,
            permission_mode: None,
            automation_id: None,
            automation_run_id: None,
        })
        .await
        .expect("create home chat");

    let live_home = stack
        .service
        .ensure_live_bot_chat(&home_chat.chat_id, Some(&bot.bot))
        .await
        .expect("wake home chat");

    assert_eq!(agent_handle.recorded_modes(), vec!["auto".to_string()]);
    assert!(
        agent_handle
            .recorded_config_calls()
            .contains(&("model".to_string(), "auto-sonnet".to_string()))
    );
    assert!(
        agent_handle
            .recorded_config_calls()
            .contains(&("thought_level".to_string(), "medium".to_string()))
    );

    let home_auto = stack
        .service
        .create_automation(CreateBotAutomationRequest {
            bot_id: bot.bot.id.clone(),
            name: "Home Digest".to_string(),
            prompt: "Summarize alerts".to_string(),
            schedule: BotAutomationSchedule::Daily { hour: 9, minute: 0 },
            timezone: Some("UTC".to_string()),
            target_mode: BotAutomationTargetMode::HomeChat,
            precheck: None,
            pipeline: None,
            enabled: true,
            missed_run_grace_ms: None,
        })
        .await
        .expect("create home automation");

    let scheduler = AutomationSchedulerService::start(AutomationSchedulerConfig::new(
        stack.db.clone(),
        Arc::clone(&stack.chat_runtime),
        stack.service.clone(),
    ))
    .await
    .expect("start real scheduler");

    // Start an unrelated user turn on HomeChat and hold it in flight.
    live_home
        .submit_prompt("User question".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit user prompt");
    let user_latch = timeout(Duration::from_secs(2), agent_handle.next_latch())
        .await
        .expect("user turn started");

    // Trigger automation while the user turn is active; it queues behind the user turn.
    let auto_run = scheduler
        .run_now(home_auto.id.clone())
        .await
        .expect("trigger home automation");

    let dispatched_ok = wait_until(40, 20, || async {
        stack
            .service
            .list_automation_runs(home_auto.id.clone(), 5)
            .await
            .expect("runs")
            .iter()
            .any(|r| r.id == auto_run.id && r.chat_id.as_ref() == Some(&home_chat.chat_id))
    })
    .await;
    assert!(dispatched_ok, "automation run should queue onto HomeChat");

    // Finish the unrelated user turn -> automation run must remain Running!
    user_latch.end_turn();

    let auto_latch = timeout(Duration::from_secs(2), agent_handle.next_latch())
        .await
        .expect("queued automation turn should start after user turn finishes");

    sleep(Duration::from_millis(60)).await;

    let mid_runs = stack
        .service
        .list_automation_runs(home_auto.id.clone(), 5)
        .await
        .expect("mid runs");

    let mid_run = mid_runs
        .iter()
        .find(|r| r.id == auto_run.id)
        .expect("run exists");

    assert_eq!(
        mid_run.status,
        BotAutomationRunStatus::Running,
        "unrelated user turn settling on HomeChat must not steal automation completion"
    );

    // Finish the automation turn -> run completes as Succeeded with the automation's own reply.
    auto_latch.end_turn();

    let auto_done = wait_until(40, 20, || async {
        stack
            .service
            .list_automation_runs(home_auto.id.clone(), 5)
            .await
            .expect("runs")
            .iter()
            .any(|r| {
                r.id == auto_run.id
                    && r.status == BotAutomationRunStatus::Succeeded
                    && r.summary_text.as_deref() == Some("Automation audit done")
            })
    })
    .await;

    assert!(
        auto_done,
        "correlated automation turn must settle the run with its own assistant summary"
    );

    scheduler.shutdown().await;
    stack.shutdown().await;
}

#[tokio::test]
async fn worker_session_skips_bot_preamble_mcp_tools_and_memory_reconcile() {
    let stack = TestBotStack::start().await;
    let created = stack
        .create_bot("DumpBot", Some("Coordinates dump analysis."), None)
        .await;

    let home_dir = stack.service.bot_home_dir(&created.bot.slug).expect("home");
    let worker_dir = TempDir::new().expect("worker dir");

    // Seed an entry into Bot Home MEMORY.md so we can verify worker turns don't reconcile it.
    stack
        .service
        .save_owner_memory(created.bot.id.clone(), "- Keep this entry\n".to_string())
        .await
        .expect("seed memory");

    let provider = stack
        .db
        .read(|db| db.list_providers())
        .await
        .expect("providers")
        .into_iter()
        .find(|p| p.id == stack.provider_id)
        .expect("provider");

    let worker_chat = stack
        .service
        .create_bot_chat(CreateBotChatRequest {
            bot: created.bot.clone(),
            provider,
            title: Some("Neon Dump Worker".to_string()),
            set_as_home_chat: false,
            mode: BotSessionMode::Normal,
            is_worker_session: true,
            workspace_id_override: None,
            cwd_override: Some(worker_dir.path().to_string_lossy().into_owned()),
            model_override: None,
            thought_level_override: None,
            permission_mode: None,
            automation_id: None,
            automation_run_id: None,
        })
        .await
        .expect("create worker chat");

    assert_eq!(
        worker_chat.cwd,
        worker_dir.path().to_string_lossy().as_ref()
    );
    assert!(
        worker_chat
            .backend_meta
            .bot_session
            .as_ref()
            .is_some_and(|meta| meta.is_worker_session)
    );

    // 1. PromptInjector must return None for worker sessions (no Bot Home SOUL/MEMORY injection).
    let prefix = stack
        .service
        .turn_context()
        .prepare_prompt_prefix(
            &worker_chat.chat_id,
            &created.bot.workspace_id,
            "Analyze win/1322465",
        )
        .await;

    assert!(
        prefix.is_none(),
        "worker session must skip Bot Home preamble injection, got: {prefix:?}"
    );

    // 2. Built-in Bot MCP tools must be hidden and refused for worker grants.
    let worker_ep = stack.issue_grant(
        &worker_chat.chat_id,
        worker_dir.path(),
        Some(BotMcpContext {
            bot_id: created.bot.id.clone(),
            mode: BotSessionMode::Normal,
            is_worker_session: true,
        }),
    );

    let list_resp = post_mcp_loopback_request(
        &worker_ep.url,
        &worker_ep.token,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    )
    .await
    .expect("tools/list");

    let listed_names: Vec<&str> = list_resp["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();

    assert!(
        !listed_names.iter().any(|name| name.starts_with("bot_")),
        "worker sessions must not expose bot_* MCP tools: {listed_names:?}"
    );

    let call_resp = call_mcp_tool(&worker_ep, 2, BOT_ITEM_LIST_TOOL_NAME, json!({})).await;
    assert!(
        call_resp.get("error").is_some() || call_resp["result"]["isError"] == json!(true),
        "worker session call to bot_item_list must be rejected: {call_resp}"
    );

    // 3. Turn settlement on a worker session must not run MEMORY.md anti-deletion restoration.
    fs::write(home_dir.join(MEMORY_FILE_NAME), "").expect("clear memory directly");

    stack
        .chat_runtime
        .host_events()
        .emit(HostEvent::TurnSettled {
            chat_id: worker_chat.chat_id.clone(),
            workspace_id: created.bot.workspace_id.clone(),
            outcome: TurnOutcome::Completed,
            assistant_text: "Done analyzing dump".to_string(),
            correlation_id: None,
        });

    sleep(Duration::from_millis(80)).await;

    let disk_after = fs::read_to_string(home_dir.join(MEMORY_FILE_NAME)).expect("read memory");
    assert_eq!(
        disk_after, "",
        "worker session TurnSettled must not trigger Bot Home MEMORY.md reconciliation"
    );

    stack.shutdown().await;
}

#[tokio::test]
async fn bot_automation_validates_and_sanitizes_pipeline_definitions() {
    let stack = TestBotStack::start().await;
    let created = stack.create_bot("PipelineBot", None, None).await;

    let valid_pipeline = BotAutomationPipeline {
        workspace_id: None,
        cwd: Some("  F:/Temp/DumpAnalysis  ".to_string()),
        max_concurrent_items: 99,
        task_timeout_secs: 5,
        targets: vec![
            BotPipelineTarget {
                id: "neon".to_string(),
                name: "Neon".to_string(),
                provider_id: ProviderId::from("antigravity"),
                model_override: Some("  gemini-4-neon  ".to_string()),
                thought_level_override: Some("xhigh".to_string()),
                permission_mode: Some("auto".to_string()),
                prompt_template: "Analyze {{item.rel_dir}}".to_string(),
                report_path_template: Some("{{item.dir}}/neon.md".to_string()),
            },
            BotPipelineTarget {
                id: "astra".to_string(),
                name: "Astra".to_string(),
                provider_id: ProviderId::from("codex"),
                model_override: Some("gpt-6.3-astra".to_string()),
                thought_level_override: Some("xhigh".to_string()),
                permission_mode: Some("full-access".to_string()),
                prompt_template: "Analyze {{item.rel_dir}}".to_string(),
                report_path_template: Some("{{item.dir}}/astra.md".to_string()),
            },
        ],
        summary: BotPipelineSummaryConfig {
            mode: BotSummaryMode::LlmToHomeChat,
            prompt_template: "  Summarize {{item.rel_dir}}  ".to_string(),
            alert_on_script_error: true,
        },
    };

    // Empty top-level prompt is allowed when pipeline is configured, and numeric bounds clamp.
    let saved = stack
        .service
        .create_automation(CreateBotAutomationRequest {
            bot_id: created.bot.id.clone(),
            name: "Dump Analysis".to_string(),
            prompt: "   ".to_string(),
            schedule: BotAutomationSchedule::Cron {
                expression: "*/5 * * * *".to_string(),
            },
            timezone: None,
            target_mode: BotAutomationTargetMode::HomeChat,
            precheck: Some(BotAutomationPrecheck {
                command: "python download_dumps.py --json --exit-on-noop".to_string(),
                timeout_secs: 9_999,
                cwd: Some("  F:/Temp/DumpAnalysis  ".to_string()),
                mode: BotScriptMode::JsonFanOut,
            }),
            pipeline: Some(valid_pipeline.clone()),
            enabled: true,
            missed_run_grace_ms: None,
        })
        .await
        .expect("create pipeline automation");

    let pre = saved.precheck.as_ref().expect("precheck");
    assert_eq!(pre.timeout_secs, MAX_PRECHECK_TIMEOUT_SECS);
    assert_eq!(pre.cwd.as_deref(), Some("F:/Temp/DumpAnalysis"));
    assert_eq!(pre.mode, BotScriptMode::JsonFanOut);

    let pipe = saved.pipeline.as_ref().expect("pipeline");
    assert_eq!(pipe.cwd.as_deref(), Some("F:/Temp/DumpAnalysis"));
    assert_eq!(pipe.max_concurrent_items, 8);
    assert_eq!(pipe.task_timeout_secs, 30);
    assert_eq!(
        pipe.targets[0].model_override.as_deref(),
        Some("gemini-4-neon")
    );
    assert_eq!(pipe.summary.prompt_template, "Summarize {{item.rel_dir}}");

    // Clearing pipeline while prompt is still empty must fail.
    let clear_err = stack
        .service
        .update_automation(UpdateBotAutomationRequest {
            automation_id: saved.id.clone(),
            name: None,
            prompt: None,
            schedule: None,
            timezone: FieldPatch::Unchanged,
            target_mode: None,
            precheck: FieldPatch::Unchanged,
            pipeline: FieldPatch::Clear,
            enabled: None,
            missed_run_grace_ms: None,
        })
        .await
        .expect_err("clearing pipeline with empty prompt must fail");
    assert!(matches!(clear_err, BotError::InvalidInput(_)));

    // Duplicate target IDs (case-insensitive) must be rejected.
    let mut dup_pipeline = valid_pipeline.clone();
    dup_pipeline.targets[1].id = "NEON".to_string();

    let dup_err = stack
        .service
        .create_automation(CreateBotAutomationRequest {
            bot_id: created.bot.id.clone(),
            name: "Bad Dup".to_string(),
            prompt: String::new(),
            schedule: BotAutomationSchedule::Hourly { minute: 0 },
            timezone: None,
            target_mode: BotAutomationTargetMode::HomeChat,
            precheck: None,
            pipeline: Some(dup_pipeline),
            enabled: true,
            missed_run_grace_ms: None,
        })
        .await
        .expect_err("duplicate target id must fail");
    assert!(matches!(dup_err, BotError::InvalidInput(_)));

    // Invalid target ID characters (path separator) must be rejected.
    let mut bad_id_pipeline = valid_pipeline;
    bad_id_pipeline.targets[0].id = "../escape".to_string();

    let bad_id_err = stack
        .service
        .create_automation(CreateBotAutomationRequest {
            bot_id: created.bot.id.clone(),
            name: "Bad Id".to_string(),
            prompt: String::new(),
            schedule: BotAutomationSchedule::Hourly { minute: 0 },
            timezone: None,
            target_mode: BotAutomationTargetMode::HomeChat,
            precheck: None,
            pipeline: Some(bad_id_pipeline),
            enabled: true,
            missed_run_grace_ms: None,
        })
        .await
        .expect_err("invalid target id must fail");
    assert!(matches!(bad_id_err, BotError::InvalidInput(_)));

    stack.shutdown().await;
}

#[tokio::test]
async fn json_fan_out_precheck_uses_override_cwd_and_enforces_stdout_head_cap() {
    let dir = TempDir::new().expect("temp dir");
    let sub_dir = dir.path().join("dump_root");
    fs::create_dir_all(&sub_dir).expect("create sub dir");

    let payload = json!({
        "schemaVersion": 1,
        "action": "dispatch",
        "root": "F:/Temp/DumpAnalysis",
        "items": [{
            "key": "win/1322465",
            "id": 1322465,
            "platform": "win",
            "rel_dir": "win/1322465",
            "dir": "F:/Temp/DumpAnalysis/win/1322465",
            "subject": "D3D12 crash"
        }],
        "errors": [{
            "id": 9999,
            "stage": "download",
            "message": "temporary timeout"
        }]
    });

    fs::write(
        sub_dir.join("payload.json"),
        serde_json::to_string(&payload).expect("serialize payload"),
    )
    .expect("write payload");

    let resolved = resolve_script_cwd(
        &BotAutomationPrecheck {
            command: "echo ok".to_string(),
            timeout_secs: 10,
            cwd: Some("dump_root".to_string()),
            mode: BotScriptMode::JsonFanOut,
        },
        dir.path(),
    );
    assert_eq!(resolved, sub_dir);

    let read_cmd = if cfg!(windows) {
        "type payload.json"
    } else {
        "cat payload.json"
    };

    let res = run_precheck(
        &BotAutomationPrecheck {
            command: read_cmd.to_string(),
            timeout_secs: 15,
            cwd: Some("dump_root".to_string()),
            mode: BotScriptMode::JsonFanOut,
        },
        dir.path(),
    )
    .await;

    assert_eq!(res.exit_code, Some(0));
    assert!(res.error.is_none());

    match evaluate_script_outcome(BotScriptMode::JsonFanOut, &res) {
        ScriptEvaluation::Dispatch {
            root,
            items,
            script_errors,
        } => {
            assert_eq!(root.as_deref(), Some("F:/Temp/DumpAnalysis"));
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].key, "win/1322465");
            assert_eq!(script_errors, vec!["[download] #9999: temporary timeout"]);
        }
        other => panic!("expected Dispatch, got {other:?}"),
    }

    // Overflowing the 128 KiB stdout cap must fail cleanly without stalling the child process.
    let huge_json = format!(
        "{{\"schemaVersion\":1,\"action\":\"dispatch\",\"items\":[{{\"key\":\"k\",\"pad\":\"{}\"}}]}}",
        "X".repeat(MAX_JSON_SCRIPT_STDOUT_BYTES + 16_384)
    );
    fs::write(sub_dir.join("huge.json"), huge_json).expect("write huge json");

    let huge_cmd = if cfg!(windows) {
        "type huge.json"
    } else {
        "cat huge.json"
    };

    let huge_res = run_precheck(
        &BotAutomationPrecheck {
            command: huge_cmd.to_string(),
            timeout_secs: 15,
            cwd: Some("dump_root".to_string()),
            mode: BotScriptMode::JsonFanOut,
        },
        dir.path(),
    )
    .await;

    assert!(huge_res.truncated);
    assert!(huge_res.stdout.len() <= MAX_JSON_SCRIPT_STDOUT_BYTES);
    assert!(huge_res.error.is_some());
    assert!(matches!(
        evaluate_script_outcome(BotScriptMode::JsonFanOut, &huge_res),
        ScriptEvaluation::Error { .. }
    ));
}

#[test]
fn evaluate_script_outcome_covers_exit_code_and_json_fan_out_cases() {
    let make_res = |exit_code: Option<i32>,
                    timed_out: bool,
                    stdout: &str,
                    stderr: &str,
                    error: Option<&str>| {
        BotAutomationPrecheckResult {
            command: "script".to_string(),
            exit_code,
            timed_out,
            duration_ms: 12,
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
            truncated: false,
            error: error.map(str::to_string),
        }
    };

    // ExitCode mode.
    assert!(matches!(
        evaluate_script_outcome(
            BotScriptMode::ExitCode,
            &make_res(Some(0), false, "", "", None)
        ),
        ScriptEvaluation::Dispatch { items, .. } if items.is_empty()
    ));

    assert!(matches!(
        evaluate_script_outcome(
            BotScriptMode::ExitCode,
            &make_res(Some(1), false, "", "", None)
        ),
        ScriptEvaluation::Noop { .. }
    ));

    assert!(matches!(
        evaluate_script_outcome(
            BotScriptMode::ExitCode,
            &make_res(None, true, "", "", Some("timed out"))
        ),
        ScriptEvaluation::Error { .. }
    ));

    // JsonFanOut: noisy banner + duplicate keys deduplicated.
    let noisy_dispatch = concat!(
        "warning: using cached credentials\n",
        r#"{"schemaVersion":1,"action":"dispatch","root":"F:/Temp/DumpAnalysis","items":[{"key":"win/1","rel_dir":"win/1"},{"key":"win/1","rel_dir":"dup"},{"key":"ps5/2","rel_dir":"ps5/2"}],"errors":[]}"#
    );

    match evaluate_script_outcome(
        BotScriptMode::JsonFanOut,
        &make_res(Some(0), false, noisy_dispatch, "", None),
    ) {
        ScriptEvaluation::Dispatch { items, .. } => {
            assert_eq!(items.len(), 2);
            assert_eq!(items[0].key, "win/1");
            assert_eq!(items[0].fields.get("rel_dir"), Some(&json!("win/1")));
            assert_eq!(items[1].key, "ps5/2");
        }
        other => panic!("expected deduplicated Dispatch, got {other:?}"),
    }

    // JsonFanOut: noop JSON with exit code 2, and bare exit code 2 with empty stdout.
    assert!(matches!(
        evaluate_script_outcome(
            BotScriptMode::JsonFanOut,
            &make_res(
                Some(SCRIPT_EXIT_NOOP),
                false,
                r#"{"schemaVersion":1,"action":"noop","items":[]}"#,
                "",
                None,
            )
        ),
        ScriptEvaluation::Noop { .. }
    ));

    assert!(matches!(
        evaluate_script_outcome(
            BotScriptMode::JsonFanOut,
            &make_res(Some(SCRIPT_EXIT_NOOP), false, "", "", None)
        ),
        ScriptEvaluation::Noop { .. }
    ));

    // JsonFanOut: dispatch with zero items degrades to Noop.
    assert!(matches!(
        evaluate_script_outcome(
            BotScriptMode::JsonFanOut,
            &make_res(
                Some(0),
                false,
                r#"{"schemaVersion":1,"action":"dispatch","items":[]}"#,
                "",
                None,
            )
        ),
        ScriptEvaluation::Noop { .. }
    ));

    // JsonFanOut: action=error returns formatted script_errors.
    let error_json = r#"{"schemaVersion":1,"action":"error","items":[],"errors":[{"stage":"appdump","message":"login expired"}]}"#;

    match evaluate_script_outcome(
        BotScriptMode::JsonFanOut,
        &make_res(Some(1), false, error_json, "", None),
    ) {
        ScriptEvaluation::Error {
            message,
            script_errors,
        } => {
            assert_eq!(message, "[appdump] login expired");
            assert_eq!(script_errors, vec!["[appdump] login expired"]);
        }
        other => panic!("expected Error, got {other:?}"),
    }

    // JsonFanOut: unsupported schemaVersion, empty key, non-zero dispatch, and stderr crash.
    assert!(matches!(
        evaluate_script_outcome(
            BotScriptMode::JsonFanOut,
            &make_res(
                Some(0),
                false,
                r#"{"schemaVersion":99,"action":"noop"}"#,
                "",
                None,
            )
        ),
        ScriptEvaluation::Error { .. }
    ));

    assert!(matches!(
        evaluate_script_outcome(
            BotScriptMode::JsonFanOut,
            &make_res(
                Some(0),
                false,
                r#"{"schemaVersion":1,"action":"dispatch","items":[{"key":"   "}]}"#,
                "",
                None,
            )
        ),
        ScriptEvaluation::Error { .. }
    ));

    assert!(matches!(
        evaluate_script_outcome(
            BotScriptMode::JsonFanOut,
            &make_res(
                Some(1),
                false,
                r#"{"schemaVersion":1,"action":"dispatch","items":[{"key":"win/1"}]}"#,
                "",
                None,
            )
        ),
        ScriptEvaluation::Error { .. }
    ));

    match evaluate_script_outcome(
        BotScriptMode::JsonFanOut,
        &make_res(
            Some(1),
            false,
            "",
            "Traceback:\nRuntimeError: auth failed\n",
            None,
        ),
    ) {
        ScriptEvaluation::Error { message, .. } => {
            assert!(message.contains("exit code 1"));
            assert!(message.contains("RuntimeError: auth failed"));
        }
        other => panic!("expected Error with stderr tail, got {other:?}"),
    }

    assert_eq!(
        format_script_error_entry(&BotScriptErrorEntry {
            id: Some(json!("win/42")),
            stage: None,
            message: "corrupt archive".to_string(),
        }),
        "win/42: corrupt archive"
    );
}

#[test]
fn template_renderer_interpolates_item_target_summary_and_blocks_reinterpolation() {
    let mut fields = Map::new();
    fields.insert("rel_dir".to_string(), json!("win/1322465"));
    fields.insert("dir".to_string(), json!("F:/Temp/DumpAnalysis/win/1322465"));

    fields.insert("platform".to_string(), json!("win"));
    fields.insert(
        "subject".to_string(),
        json!("Crash with literal {{target.id}} and {{cwd}}"),
    );
    fields.insert(
        "urls".to_string(),
        json!(["https://a.example/1", "https://a.example/2"]),
    );
    fields.insert("meta".to_string(), json!({"build": 4201}));

    let item = BotScriptItem {
        key: "win/1322465".to_string(),
        fields,
    };

    let target = BotPipelineTarget {
        id: "neon".to_string(),
        name: "Neon".to_string(),
        provider_id: ProviderId::from("antigravity"),
        model_override: Some("gemini-4-neon".to_string()),
        thought_level_override: Some("xhigh".to_string()),
        permission_mode: None,
        prompt_template: String::new(),
        report_path_template: None,
    };

    let scratch = default_scratch_dir_for_cwd("F:/Temp/DumpAnalysis");
    assert_eq!(scratch, "F:/Temp/DumpAnalysis/.scratch");

    let ctx = TemplateContext {
        item: Some(&item),
        target: Some(&target),
        root: Some("F:/Temp/DumpAnalysis"),
        cwd: Some("F:/Temp/DumpAnalysis"),
        scratch_dir: Some(&scratch),
        automation_id: Some("auto-1"),
        automation_name: Some("Dump Pipeline"),
        run_id: Some("run-7"),
        results_markdown: None,
        script_errors: None,
        summary_targets: HashMap::new(),
    };

    let prompt = render_template_strict(
        "分析 {{item.rel_dir}} 目录下的 dump（{{ item.platform }} / build {{item.meta.build}}），写入 {{item.rel_dir}}/{{target.id}}.md，临时目录 {{scratch_dir}}。标题：{{item.subject}}，链接：{{item.urls}}",
        &ctx,
    )
    .expect("strict render should succeed");

    assert_eq!(
        prompt,
        "分析 win/1322465 目录下的 dump（win / build 4201），写入 win/1322465/neon.md，临时目录 F:/Temp/DumpAnalysis/.scratch。标题：Crash with literal {{target.id}} and {{cwd}}，链接：https://a.example/1, https://a.example/2"
    );

    let report_rel =
        render_template_strict("{{item.dir}}/{{target.id}}.md", &ctx).expect("report path");
    assert_eq!(report_rel, "F:/Temp/DumpAnalysis/win/1322465/neon.md");
    assert_eq!(
        resolve_report_path("win/1322465/neon.md", Path::new("F:/Temp/DumpAnalysis")),
        Path::new("F:/Temp/DumpAnalysis").join("win/1322465/neon.md")
    );

    // Unknown placeholders remain verbatim in non-strict mode and fail strict mode.
    let partial = render_template(
        "key={{{item.key}}} missing={{item.typo}} code={{ a + b }} open={{unclosed",
        &ctx,
    );
    assert_eq!(
        partial.text,
        "key={win/1322465} missing={{item.typo}} code={{ a + b }} open={{unclosed"
    );
    assert_eq!(partial.unresolved, vec!["item.typo"]);
    assert!(render_template_strict("{{item.typo}}", &ctx).is_err());

    // Fan-in summary rendering supports per-target lookup (case-insensitive) and overview blocks.
    let mut summary_targets = HashMap::new();

    summary_targets.insert(
        "neon".to_string(),
        SummaryTargetValues {
            target_id: "neon",
            target_name: "Neon",
            status: "succeeded",
            report_path: Some("F:/Temp/DumpAnalysis/win/1322465/neon.md"),
            report: "Intel 14900K hardware fault",
        },
    );

    summary_targets.insert(
        "astra".to_string(),
        SummaryTargetValues {
            target_id: "astra",
            target_name: "Astra",
            status: "succeeded",
            report_path: Some("F:/Temp/DumpAnalysis/win/1322465/astra.md"),
            report: "D3D12 null deref",
        },
    );

    let summary_ctx = TemplateContext {
        item: Some(&item),
        results_markdown: Some("## Neon\n...\n## Astra\n..."),
        script_errors: Some("[download] #9999: timeout"),
        summary_targets,
        ..TemplateContext::default()
    };

    let summary_prompt = render_template_strict(
        "已处理 {{item.key}} | Neon({{target.neon.status}}): {{target.neon.report}} | Astra: {{target.ASTRA.report}} | errs: {{script_errors}}",
        &summary_ctx,
    )
    .expect("summary render");

    assert_eq!(
        summary_prompt,
        "已处理 win/1322465 | Neon(succeeded): Intel 14900K hardware fault | Astra: D3D12 null deref | errs: [download] #9999: timeout"
    );
}

struct ScriptedPrecheckRunner {
    responses: Mutex<Vec<BotAutomationPrecheckResult>>,
    call_count: AtomicU64,
}

impl ScriptedPrecheckRunner {
    fn new(responses: Vec<BotAutomationPrecheckResult>) -> Self {
        Self {
            responses: Mutex::new(responses),
            call_count: AtomicU64::new(0),
        }
    }

    fn calls(&self) -> u64 {
        self.call_count.load(Ordering::Acquire)
    }
}

impl AutomationPrecheckRunner for ScriptedPrecheckRunner {
    fn run<'a>(
        &'a self,
        precheck: &'a BotAutomationPrecheck,
        _cwd: &'a Path,
    ) -> BoxFuture<'a, BotAutomationPrecheckResult> {
        let idx = self.call_count.fetch_add(1, Ordering::AcqRel) as usize;
        let guard = self.responses.lock();

        let res = guard
            .get(idx)
            .or_else(|| guard.last())
            .cloned()
            .unwrap_or_else(|| BotAutomationPrecheckResult {
                command: precheck.command.clone(),
                exit_code: Some(0),
                timed_out: false,
                duration_ms: 5,
                stdout: r#"{"schemaVersion":1,"action":"noop","items":[]}"#.to_string(),
                stderr: String::new(),
                truncated: false,
                error: None,
            });

        drop(guard);

        Box::pin(async move { res })
    }
}

#[tokio::test]
async fn pipeline_end_to_end_fan_out_report_files_and_llm_fan_in_summary() {
    let dump_root = TempDir::new().expect("dump root");
    let issue_dir = dump_root.path().join("win").join("1322465");
    fs::create_dir_all(&issue_dir).expect("create issue dir");

    let dump_root_str = dump_root.path().to_string_lossy().replace('\\', "/");
    let issue_dir_str = issue_dir.to_string_lossy().replace('\\', "/");

    let captured_prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_for_factory = Arc::clone(&captured_prompts);
    let issue_dir_for_factory = issue_dir.clone();

    let (factory, _agent_handle) = ScriptedAgentClient::builder()
        .default_turn(move |submission| {
            let text = submission.text.clone();
            captured_for_factory.lock().push(text.clone());

            let reply = if text.contains("neon.md") {
                fs::write(
                    issue_dir_for_factory.join("neon.md"),
                    "Intel 14900K hardware bug",
                )
                .expect("write neon report");
                "Neon wrote neon.md".to_string()
            } else if text.contains("astra.md") {
                fs::write(
                    issue_dir_for_factory.join("astra.md"),
                    "D3D12 null pointer deref",
                )
                .expect("write astra report");
                "Astra wrote astra.md".to_string()
            } else {
                "已处理dump win/1322465 Neon认为原因是Intel 14900K硬件问题，Astra认为原因是D3D12空指针"
                    .to_string()
            };

            TurnScript::Reply(reply)
        })
        .build_factory();

    let stack = TestBotStack::start_with_factory(factory).await;
    let providers = stack.chat_runtime.harnesses().default_builtin_providers();
    assert!(
        providers.len() >= 2,
        "expected at least two mock providers in default registry"
    );
    let provider_a = providers[0].id.clone();
    let provider_b = providers[1].id.clone();

    // Give the Bot its own Home model override so we can verify worker sessions stay isolated.
    let created = stack
        .service
        .create_bot(CreateBotInput {
            name: "DumpBot".to_string(),
            description: Some("Automated crash analyzer".to_string()),
            provider_id: provider_a.clone(),
            model_override: Some("bot-home-model".to_string()),
            thought_level_override: Some("low".to_string()),
            permission_mode: Some("plan".to_string()),
            avatar_emoji: None,
            avatar_color: None,
        })
        .await
        .expect("create dump bot");

    let script_stdout = json!({
        "schemaVersion": 1,
        "action": "dispatch",
        "root": dump_root_str,
        "items": [{
            "key": "win/1322465",
            "id": 1322465,
            "platform": "win",
            "rel_dir": "win/1322465",
            "dir": issue_dir_str,
            "subject": "D3D12 crash"
        }],
        "errors": []
    })
    .to_string();

    let precheck_runner = Arc::new(ScriptedPrecheckRunner::new(vec![
        BotAutomationPrecheckResult {
            command: "python download_dumps.py --json".to_string(),
            exit_code: Some(0),
            timed_out: false,
            duration_ms: 15,
            stdout: script_stdout,
            stderr: String::new(),
            truncated: false,
            error: None,
        },
    ]));

    let automation = stack
        .service
        .create_automation(CreateBotAutomationRequest {
            bot_id: created.bot.id.clone(),
            name: "Dump Analysis Pipeline".to_string(),
            prompt: String::new(),
            schedule: BotAutomationSchedule::Cron {
                expression: "*/5 * * * *".to_string(),
            },
            timezone: None,
            target_mode: BotAutomationTargetMode::HomeChat,
            precheck: Some(BotAutomationPrecheck {
                command: "python download_dumps.py --json".to_string(),
                timeout_secs: 60,
                cwd: Some(dump_root_str.clone()),
                mode: BotScriptMode::JsonFanOut,
            }),
            pipeline: Some(BotAutomationPipeline {
                workspace_id: None,
                cwd: Some(dump_root_str.clone()),
                max_concurrent_items: 1,
                task_timeout_secs: 60,
                targets: vec![
                    BotPipelineTarget {
                        id: "neon".to_string(),
                        name: "Neon".to_string(),
                        provider_id: provider_a.clone(),
                        model_override: Some("gemini-4-neon".to_string()),
                        thought_level_override: Some("xhigh".to_string()),
                        permission_mode: None,
                        prompt_template:
                            "分析 {{item.rel_dir}} 目录下的 dump，将结论写入 {{item.rel_dir}}/neon.md"
                                .to_string(),
                        report_path_template: Some("{{item.dir}}/neon.md".to_string()),
                    },
                    BotPipelineTarget {
                        id: "astra".to_string(),
                        name: "Astra".to_string(),
                        provider_id: provider_b.clone(),
                        model_override: Some("gpt-6.3-astra".to_string()),
                        thought_level_override: Some("xhigh".to_string()),
                        permission_mode: Some("full-access".to_string()),
                        prompt_template:
                            "分析 {{item.rel_dir}} 目录下的 dump，将结论写入 {{item.rel_dir}}/astra.md"
                                .to_string(),
                        report_path_template: Some("{{item.dir}}/astra.md".to_string()),
                    },
                ],
                summary: BotPipelineSummaryConfig {
                    mode: BotSummaryMode::LlmToHomeChat,
                    prompt_template: "已处理 {{item.key}}：Neon={{target.neon.report}}；Astra={{target.astra.report}}"
                        .to_string(),
                    alert_on_script_error: true,
                },
            }),
            enabled: true,
            missed_run_grace_ms: None,
        })
        .await
        .expect("create pipeline automation");

    let scheduler = AutomationSchedulerService::start(AutomationSchedulerConfig {
        db: stack.db.clone(),
        chat_runtime: Arc::clone(&stack.chat_runtime),
        bot_service: stack.service.clone(),
        tick_interval: Duration::from_secs(3600),
        clock: None,
        precheck_runner: Some(Arc::clone(&precheck_runner) as Arc<dyn AutomationPrecheckRunner>),
        dispatcher: None,
        pipeline_executor: None,
    })
    .await
    .expect("start scheduler");

    // 1. Dry-run previews rendered prompts and report paths without creating runs or chats.
    let dry = scheduler
        .dry_run_script(automation.id.clone())
        .await
        .expect("dry run script");

    assert_eq!(dry.items.len(), 1);
    assert_eq!(dry.items[0].item_key, "win/1322465");
    assert_eq!(dry.items[0].targets.len(), 2);
    assert!(
        dry.items[0].targets[0]
            .rendered_prompt
            .contains("win/1322465/neon.md")
    );
    assert_eq!(
        dry.items[0].targets[1].rendered_report_path.as_deref(),
        Some(format!("{issue_dir_str}/astra.md").as_str())
    );
    assert!(
        stack
            .service
            .list_automation_runs(automation.id.clone(), 10)
            .await
            .expect("list runs")
            .is_empty(),
        "dry_run_script must not persist any run record"
    );

    // 2. Run the pipeline end-to-end.
    let run = scheduler
        .run_now(automation.id.clone())
        .await
        .expect("run pipeline");

    let settled = wait_until(80, 25, || {
        let service = stack.service.clone();
        let auto_id = automation.id.clone();
        let run_id = run.id.clone();

        async move {
            service
                .list_automation_runs(auto_id, 10)
                .await
                .expect("list runs")
                .into_iter()
                .find(|entry| entry.id == run_id)
                .is_some_and(|entry| entry.status.is_terminal())
        }
    })
    .await;
    assert!(settled, "pipeline run should reach terminal status");

    let final_run = stack
        .service
        .list_automation_runs(automation.id.clone(), 10)
        .await
        .expect("list runs")
        .into_iter()
        .find(|entry| entry.id == run.id)
        .expect("final run");

    assert_eq!(final_run.status, BotAutomationRunStatus::Succeeded);
    assert_eq!(final_run.item_runs.len(), 1);

    let item_run = &final_run.item_runs[0];

    assert_eq!(item_run.status, BotPipelineItemStatus::Succeeded);
    assert_eq!(item_run.tasks.len(), 2);
    assert!(
        item_run
            .tasks
            .iter()
            .all(|t| t.status == BotPipelineTaskStatus::Succeeded && t.chat_id.is_some())
    );
    assert!(item_run.summary_chat_id.is_some());
    assert!(
        final_run
            .summary_text
            .as_deref()
            .is_some_and(|s| s.contains("Intel 14900K") && s.contains("D3D12"))
    );

    // Verify worker chat isolation: distinct providers, target overrides (not Bot Home's), worker flag.
    let neon_chat_id = item_run.tasks[0].chat_id.clone().expect("neon chat");
    let astra_chat_id = item_run.tasks[1].chat_id.clone().expect("astra chat");

    let (neon_chat, astra_chat) = stack
        .db
        .read(move |db| Ok((db.get_chat(&neon_chat_id)?, db.get_chat(&astra_chat_id)?)))
        .await
        .expect("load worker chats");

    let neon_chat = neon_chat.expect("neon chat exists");
    let astra_chat = astra_chat.expect("astra chat exists");

    assert_eq!(neon_chat.provider_id.as_ref(), Some(&provider_a));
    assert_eq!(neon_chat.last_model_id.as_deref(), Some("gemini-4-neon"));
    assert_eq!(neon_chat.last_thought_level.as_deref(), Some("xhigh"));
    assert_eq!(
        neon_chat.last_mode_id, None,
        "worker must not inherit Bot Home permission_mode"
    );
    assert!(
        neon_chat
            .backend_meta
            .bot_session
            .as_ref()
            .is_some_and(|m| m.is_worker_session)
    );
    assert_eq!(neon_chat.cwd, dump_root_str);

    assert_eq!(astra_chat.provider_id.as_ref(), Some(&provider_b));
    assert_eq!(astra_chat.last_model_id.as_deref(), Some("gpt-6.3-astra"));
    assert_eq!(astra_chat.last_mode_id.as_deref(), Some("full-access"));
    assert!(
        astra_chat
            .backend_meta
            .bot_session
            .as_ref()
            .is_some_and(|m| m.is_worker_session)
    );

    // Verify Fan-in LLM summary prompt received both file-based report contents.
    {
        let prompts = captured_prompts.lock();

        assert!(
            prompts.iter().any(|text| {
                text.contains("Intel 14900K hardware bug")
                    && text.contains("D3D12 null pointer deref")
            }),
            "summary turn prompt must include both report file contents: {prompts:?}"
        );
    }

    scheduler.shutdown().await;
    stack.shutdown().await;
}

struct ControlledPipelineExecutor {
    started_items: Mutex<Vec<(String, String)>>,
    direct_messages: Mutex<Vec<String>>,
    item_100_started: Arc<Notify>,
    release_item_100: Arc<Notify>,
    item_200_started: Arc<Notify>,
}

impl ControlledPipelineExecutor {
    fn new() -> Self {
        Self {
            started_items: Mutex::new(Vec::new()),
            direct_messages: Mutex::new(Vec::new()),
            item_100_started: Arc::new(Notify::new()),
            release_item_100: Arc::new(Notify::new()),
            item_200_started: Arc::new(Notify::new()),
        }
    }
}

impl AutomationPipelineExecutor for ControlledPipelineExecutor {
    fn execute_target<'a>(
        &'a self,
        request: PipelineTargetExecutionRequest,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> BoxFuture<'a, PipelineTaskOutcome> {
        let item_100_started = Arc::clone(&self.item_100_started);
        let release_item_100 = Arc::clone(&self.release_item_100);
        let item_200_started = Arc::clone(&self.item_200_started);

        self.started_items
            .lock()
            .push((request.item_key.clone(), request.target.id.clone()));

        Box::pin(async move {
            if request.item_key == "win/100" {
                item_100_started.notify_waiters();
                release_item_100.notified().await;

                if request.target.id == "neon" {
                    return PipelineTaskOutcome {
                        chat_id: None,
                        status: BotPipelineTaskStatus::Succeeded,
                        assistant_text: "Neon root cause: memory stomp".to_string(),
                        error_text: None,
                    };
                }

                return PipelineTaskOutcome {
                    chat_id: None,
                    status: BotPipelineTaskStatus::TimedOut,
                    assistant_text: String::new(),
                    error_text: Some("Timed out after 60s".to_string()),
                };
            }

            // `ps5/200` holds until cancelled so we can test `cancel_run`.
            item_200_started.notify_waiters();

            while !*cancel_rx.borrow() {
                if cancel_rx.changed().await.is_err() {
                    break;
                }
            }

            PipelineTaskOutcome {
                chat_id: None,
                status: BotPipelineTaskStatus::Cancelled,
                assistant_text: String::new(),
                error_text: Some("Cancelled".to_string()),
            }
        })
    }

    fn run_llm_summary<'a>(
        &'a self,
        _bot: &'a BotRecord,
        _prompt: String,
        _correlation_id: String,
        _timeout_secs: u32,
        _cancel_rx: watch::Receiver<bool>,
    ) -> BoxFuture<'a, BotResult<(ChatId, String)>> {
        Box::pin(async move {
            Err(BotError::InvalidInput(
                "unexpected LLM summary in DirectToHomeChat test".to_string(),
            ))
        })
    }

    fn post_direct_summary<'a>(
        &'a self,
        _bot: &'a BotRecord,
        text: String,
    ) -> BoxFuture<'a, BotResult<ChatId>> {
        self.direct_messages.lock().push(text);
        Box::pin(async move { Ok(ChatId::from("direct-home-chat")) })
    }
}

#[tokio::test]
async fn pipeline_decoupled_polling_item_dedup_partial_success_cancel_and_error_alerts() {
    let stack = TestBotStack::start().await;
    let bot = stack.create_bot("OpsBot", None, None).await;
    let base_now = 1_770_000_000_000u64;
    let clock = Arc::new(ManualClock::new(base_now));

    let precheck_runner = Arc::new(ScriptedPrecheckRunner::new(vec![
        // Call 1: dispatches win/100
        BotAutomationPrecheckResult {
            command: "poll".to_string(),
            exit_code: Some(0),
            timed_out: false,
            duration_ms: 5,
            stdout: r#"{"schemaVersion":1,"action":"dispatch","items":[{"key":"win/100"}]}"#
                .to_string(),
            stderr: String::new(),
            truncated: false,
            error: None,
        },
        // Call 2 (while win/100 is STILL running): re-emits win/100 + new ps5/200
        BotAutomationPrecheckResult {
            command: "poll".to_string(),
            exit_code: Some(0),
            timed_out: false,
            duration_ms: 5,
            stdout: r#"{"schemaVersion":1,"action":"dispatch","items":[{"key":"win/100"},{"key":"ps5/200"}]}"#
                .to_string(),
            stderr: String::new(),
            truncated: false,
            error: None,
        },
        // Call 3: script error #1 (alerts)
        BotAutomationPrecheckResult {
            command: "poll".to_string(),
            exit_code: Some(1),
            timed_out: false,
            duration_ms: 5,
            stdout: r#"{"schemaVersion":1,"action":"error","items":[],"errors":[{"stage":"appdump","message":"login expired"}]}"#
                .to_string(),
            stderr: String::new(),
            truncated: false,
            error: None,
        },
        // Call 4: identical script error within cooldown (deduplicated, NO alert)
        BotAutomationPrecheckResult {
            command: "poll".to_string(),
            exit_code: Some(1),
            timed_out: false,
            duration_ms: 5,
            stdout: r#"{"schemaVersion":1,"action":"error","items":[],"errors":[{"stage":"appdump","message":"login expired"}]}"#
                .to_string(),
            stderr: String::new(),
            truncated: false,
            error: None,
        },
        // Call 5: clean noop (clears dedup state)
        BotAutomationPrecheckResult {
            command: "poll".to_string(),
            exit_code: Some(2),
            timed_out: false,
            duration_ms: 5,
            stdout: r#"{"schemaVersion":1,"action":"noop","items":[]}"#.to_string(),
            stderr: String::new(),
            truncated: false,
            error: None,
        },
        // Call 6: same error after recovery (alerts again!)
        BotAutomationPrecheckResult {
            command: "poll".to_string(),
            exit_code: Some(1),
            timed_out: false,
            duration_ms: 5,
            stdout: r#"{"schemaVersion":1,"action":"error","items":[],"errors":[{"stage":"appdump","message":"login expired"}]}"#
                .to_string(),
            stderr: String::new(),
            truncated: false,
            error: None,
        },
    ]));

    let executor = Arc::new(ControlledPipelineExecutor::new());

    let auto = stack
        .service
        .create_automation(CreateBotAutomationRequest {
            bot_id: bot.bot.id.clone(),
            name: "Dedup Pipeline".to_string(),
            prompt: String::new(),
            schedule: BotAutomationSchedule::Cron {
                expression: "*/5 * * * *".to_string(),
            },
            timezone: None,
            target_mode: BotAutomationTargetMode::HomeChat,
            precheck: Some(BotAutomationPrecheck {
                command: "poll".to_string(),
                timeout_secs: 30,
                cwd: None,
                mode: BotScriptMode::JsonFanOut,
            }),
            pipeline: Some(BotAutomationPipeline {
                workspace_id: None,
                cwd: None,
                max_concurrent_items: 1,
                task_timeout_secs: 60,
                targets: vec![
                    BotPipelineTarget {
                        id: "neon".to_string(),
                        name: "Neon".to_string(),
                        provider_id: stack.provider_id.clone(),
                        model_override: None,
                        thought_level_override: None,
                        permission_mode: None,
                        prompt_template: "check {{item.key}}".to_string(),
                        report_path_template: None,
                    },
                    BotPipelineTarget {
                        id: "astra".to_string(),
                        name: "Astra".to_string(),
                        provider_id: stack.provider_id.clone(),
                        model_override: None,
                        thought_level_override: None,
                        permission_mode: None,
                        prompt_template: "check {{item.key}}".to_string(),
                        report_path_template: None,
                    },
                ],
                summary: BotPipelineSummaryConfig {
                    mode: BotSummaryMode::DirectToHomeChat,
                    prompt_template: String::new(),
                    alert_on_script_error: true,
                },
            }),
            enabled: false,
            missed_run_grace_ms: None,
        })
        .await
        .expect("create dedup pipeline");

    let scheduler = AutomationSchedulerService::start(AutomationSchedulerConfig {
        db: stack.db.clone(),
        chat_runtime: Arc::clone(&stack.chat_runtime),
        bot_service: stack.service.clone(),
        tick_interval: Duration::from_secs(3600),
        clock: Some(Arc::clone(&clock) as Arc<dyn SchedulerClock>),
        precheck_runner: Some(Arc::clone(&precheck_runner) as Arc<dyn AutomationPrecheckRunner>),
        dispatcher: None,
        pipeline_executor: Some(Arc::clone(&executor) as Arc<dyn AutomationPipelineExecutor>),
    })
    .await
    .expect("start scheduler");

    // Run 1 starts `win/100` and blocks on `release_item_100`.
    let run1 = scheduler
        .run_now(auto.id.clone())
        .await
        .expect("launch run1");
    timeout(Duration::from_secs(2), executor.item_100_started.notified())
        .await
        .expect("win/100 should start");

    // Run 2 executes its script WHILE Run 1 is still analyzing `win/100` (decoupled script lane!).
    // `win/100` must be deduplicated, and `ps5/200` must wait behind semaphore(1).
    let run2 = scheduler
        .run_now(auto.id.clone())
        .await
        .expect("launch run2 while run1 running");

    let run2_claimed_only_200 = wait_until(40, 20, || {
        let service = stack.service.clone();
        let auto_id = auto.id.clone();
        let run2_id = run2.id.clone();

        async move {
            service
                .list_automation_runs(auto_id, 10)
                .await
                .expect("list runs")
                .into_iter()
                .find(|entry| entry.id == run2_id)
                .is_some_and(|entry| {
                    entry.item_runs.len() == 1 && entry.item_runs[0].item_key == "ps5/200"
                })
        }
    })
    .await;

    assert!(
        run2_claimed_only_200,
        "run2 must skip active win/100 and claim only ps5/200"
    );

    // Confirm semaphore(1) prevented ps5/200 from starting while win/100 is active.
    assert!(
        !executor
            .started_items
            .lock()
            .iter()
            .any(|(key, _)| key == "ps5/200"),
        "ps5/200 must wait for concurrency semaphore"
    );

    // Release win/100 -> Neon succeeds, Astra times out -> PartialSucceeded + DirectToHomeChat.
    executor.release_item_100.notify_waiters();

    timeout(Duration::from_secs(2), executor.item_200_started.notified())
        .await
        .expect("ps5/200 should acquire semaphore after win/100 finishes");

    let run1_settled = wait_until(40, 20, || {
        let service = stack.service.clone();
        let auto_id = auto.id.clone();
        let run1_id = run1.id.clone();

        async move {
            service
                .list_automation_runs(auto_id, 10)
                .await
                .expect("list runs")
                .into_iter()
                .find(|entry| entry.id == run1_id)
                .is_some_and(|entry| entry.status == BotAutomationRunStatus::PartialSucceeded)
        }
    })
    .await;
    assert!(run1_settled, "run1 should finish as PartialSucceeded");

    // Cancel run2 while ps5/200 is running.
    let cancelled = scheduler
        .cancel_run(run2.id.clone())
        .await
        .expect("cancel run2");
    assert!(cancelled);

    let run2_cancelled = wait_until(40, 20, || {
        let service = stack.service.clone();
        let auto_id = auto.id.clone();
        let run2_id = run2.id.clone();

        async move {
            service
                .list_automation_runs(auto_id, 10)
                .await
                .expect("list runs")
                .into_iter()
                .find(|entry| entry.id == run2_id)
                .is_some_and(|entry| entry.status == BotAutomationRunStatus::Cancelled)
        }
    })
    .await;
    assert!(run2_cancelled, "run2 should settle as Cancelled");

    // Verify DirectToHomeChat posted win/100's partial summary (1 message so far).
    assert_eq!(executor.direct_messages.lock().len(), 1);
    assert!(executor.direct_messages.lock()[0].contains("Neon root cause: memory stomp"));

    // Script error alert deduplication: calls 3, 4 (deduped), 5 (noop clears), 6 (alerts again).
    for expected_calls in 3..=6u64 {
        let run = scheduler
            .run_now(auto.id.clone())
            .await
            .expect("trigger script alert test run");

        let done = wait_until(40, 20, || {
            let service = stack.service.clone();
            let auto_id = auto.id.clone();
            let rid = run.id.clone();

            async move {
                service
                    .list_automation_runs(auto_id, 20)
                    .await
                    .expect("list runs")
                    .into_iter()
                    .find(|entry| entry.id == rid)
                    .is_some_and(|entry| entry.status.is_terminal())
            }
        })
        .await;
        assert!(done);
        assert_eq!(precheck_runner.calls(), expected_calls);

        clock.set(base_now + expected_calls * 60_000);
    }

    let alerts_settled = wait_until(40, 20, || {
        let exec = Arc::clone(&executor);

        async move {
            exec.direct_messages
                .lock()
                .iter()
                .filter(|msg| msg.contains("Automation Script Alert"))
                .count()
                == 2
        }
    })
    .await;

    assert!(
        alerts_settled,
        "expected exactly 2 deduplicated script alerts (call 3 + call 6 after noop recovery)"
    );
    assert_eq!(SCRIPT_ERROR_ALERT_COOLDOWN_MS, 3_600_000);

    scheduler.shutdown().await;
    stack.shutdown().await;
}

#[tokio::test]
async fn direct_message_to_home_chat_updates_live_active_chat_and_persists_to_sqlite() {
    let stack = TestBotStack::start().await;
    let bot = stack.create_bot("DirectBot", None, None).await;

    // First post creates Home Chat (registered as dormant ActiveChat) and appends via ActiveChat.
    let home_chat_id = stack
        .service
        .post_direct_message_to_home_chat(
            &bot.bot,
            "已处理 dump win/1322465：Neon 与 Astra 结论汇总".to_string(),
        )
        .await
        .expect("post direct message");

    let active = stack
        .chat_runtime
        .get_active_chat(&home_chat_id)
        .expect("home chat registered in runtime");
    assert_eq!(active.transcript_item_count(), 1);

    let chat_lookup = home_chat_id.clone();

    let page = stack
        .db
        .read(move |db| db.get_transcript_tail(&chat_lookup, 10))
        .await
        .expect("read sqlite transcript");

    assert_eq!(page.items.len(), 1);

    match &page.items[0] {
        TranscriptItem::AssistantMessage(msg) => {
            assert!(msg.text.contains("win/1322465"));
            assert!(!msg.streaming);
        }
        other => panic!("expected AssistantMessage, got {other:?}"),
    }

    // Close the chat from memory and verify cold SQLite fallback append also works.
    stack
        .chat_runtime
        .close_chat_without_db(&home_chat_id, true)
        .await;
    assert!(stack.chat_runtime.get_active_chat(&home_chat_id).is_none());

    let bot_id_lookup = bot.bot.id.clone();

    let updated_bot = stack
        .db
        .read(move |db| db.get_bot(&bot_id_lookup))
        .await
        .expect("reload bot")
        .expect("bot exists");
    assert_eq!(updated_bot.home_chat_id.as_ref(), Some(&home_chat_id));

    stack
        .service
        .post_direct_message_to_home_chat(&updated_bot, "第二条离线直发消息".to_string())
        .await
        .expect("post cold direct message");

    let chat_lookup_2 = home_chat_id.clone();

    let page2 = stack
        .db
        .read(move |db| db.get_transcript_tail(&chat_lookup_2, 10))
        .await
        .expect("read second sqlite transcript");

    assert_eq!(page2.items.len(), 2);

    match &page2.items[1] {
        TranscriptItem::AssistantMessage(msg) => {
            assert_eq!(msg.text, "第二条离线直发消息");
            assert_eq!(msg.turn, 2);
        }
        other => panic!("expected second AssistantMessage, got {other:?}"),
    }

    stack.shutdown().await;
}
