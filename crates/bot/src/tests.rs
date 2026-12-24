use std::fs;
use std::sync::Arc;
use std::time::Duration;

use nmd_base::FieldPatch;
use nmd_base::id::{BotId, ChatId, ExternalChatId, ProviderId, WorkspaceId};
use nmd_chat::active_chat::PromptInjector;
use nmd_chat::agent_client::{
    BoxFuture, ClientCapabilities, ClientEvent, PromptOutcome, PromptStopReason, PromptSubmission,
    SharedAgentClient,
};
use nmd_chat::host_events::{HostAttentionType, HostEvent};
use nmd_chat::mcp::{
    BotMcpContext, BuiltinMcpGrant, HTML_RENDER_TOOL_NAME, post_mcp_loopback_request,
};
use nmd_chat::runtime::{
    ChatRuntimeConfig, default_builtin_providers, ensure_default_providers_in_db,
};
use nmd_chat::test_support::TestAgentClient;
use nmd_chat::{ChatError, ChatRuntime};
use nmd_protocol::bot::{
    BotActorType, BotItemEventType, BotItemLink, BotItemLinkType, BotItemQuestion, BotItemStatus,
    BotRecord, BotRecordPatch, BotSessionMode,
};
use nmd_protocol::chat::{ChatBackendMeta, TurnOutcome};
use nmd_protocol::workspace::{ChatLifecycle, ChatType};
use nmd_storage::Database;
use nmd_storage::blob_store::BlobStore;
use nmd_storage::html_render_store::HtmlRenderStore;
use nmd_storage::records::ChatRecord;
use nmd_storage::secret_cipher::SecretCipher;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{Notify, mpsc};
use tokio::time::{sleep, timeout};

use crate::error::BotError;
use crate::home::{
    AGENTS_FILE_NAME, BotHomeFiles, CLAUDE_FILE_NAME, MEMORY_FILE_NAME, MEMORY_TOPICS_DIR,
    SKILLS_DIR, SOUL_FILE_NAME, allocate_unique_slug, atomic_write_text, extract_specialty_preview,
    initialize_bot_home, is_starter_soul, is_valid_bot_slug, resolve_bot_home_dir,
    resolve_home_subpath, slugify_bot_name,
};
use crate::items::{
    BotItemRef, CreateBotItemRequest, UpdateBotItemRequest, sanitize_item_question,
    validate_item_create,
};
use crate::mcp_tools::{
    BOT_ITEM_ADD_TOOL_NAME, BOT_ITEM_LIST_TOOL_NAME, BOT_ITEM_SHOW_TOOL_NAME,
    BOT_ITEM_UPDATE_TOOL_NAME, BOT_MEMORY_FORGET_TOOL_NAME,
};
use crate::memory_guard::{BotMemoryGuard, normalize_memory_line_key};
use crate::preamble::{
    BotContextUpdateInput, MAX_INLINE_MEMORY_LINES, MEMORY_FENCE_END, MEMORY_FENCE_START,
    build_bot_context_update, build_bot_preamble, build_fenced_memory_block,
};
use crate::service::{BotRuntimeService, BotServiceConfig, CreateBotInput};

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

async fn start_test_bot_stack() -> (
    TempDir,
    Database,
    Arc<ChatRuntime>,
    BotRuntimeService,
    ProviderId,
) {
    let dir = TempDir::new().expect("temp dir");
    let db = Database::open_in_memory().expect("in-memory sqlite");
    let cipher = Arc::new(SecretCipher::ephemeral());

    let providers = default_builtin_providers();
    let provider_id = providers[0].id.clone();

    db.write(|db| {
        ensure_default_providers_in_db(db)?;

        Ok(())
    })
    .await
    .expect("seed default providers");

    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));

    let html_renders =
        Arc::new(HtmlRenderStore::open(dir.path().join("html")).expect("html renders"));

    let mut cfg = ChatRuntimeConfig::new(db.clone(), blobs, html_renders);

    cfg.cipher = cipher;

    let chat_runtime = ChatRuntime::start(cfg).await.expect("start chat runtime");

    let service = BotRuntimeService::start(BotServiceConfig {
        db: db.clone(),
        chat_runtime: Arc::clone(&chat_runtime),
        bots_root: dir.path().join("bots"),
    })
    .await
    .expect("start bot service");

    (dir, db, chat_runtime, service, provider_id)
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

    initialize_bot_home(&home_dir, "Scout", None).expect("init home");

    assert!(home_dir.join(SOUL_FILE_NAME).is_file());
    assert!(home_dir.join(MEMORY_FILE_NAME).is_file());
    assert!(home_dir.join(AGENTS_FILE_NAME).is_file());
    assert!(home_dir.join(CLAUDE_FILE_NAME).is_file());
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
    let (_dir, db, chat_runtime, service, provider_id) = start_test_bot_stack().await;

    let created = service
        .create_bot(CreateBotInput {
            name: "Scout".to_string(),
            description: None,
            provider_id,
            model_override: None,
            thought_level_override: None,
            permission_mode: None,
            avatar_emoji: Some("S".to_string()),
            avatar_color: None,
        })
        .await
        .expect("create bot");

    assert_eq!(created.bot.slug, "scout");
    assert!(created.bot.first_run);
    assert_eq!(created.specialty_preview, None);

    // BotHome workspace must stay hidden from standard workspace listings.
    let standard_workspaces = db
        .read(|db| db.list_workspaces())
        .await
        .expect("list standard workspaces");

    assert!(
        standard_workspaces
            .iter()
            .all(|ws| ws.id != created.bot.workspace_id)
    );

    let catalog = service.catalog_snapshot();

    assert_eq!(catalog.bots.len(), 1);
    assert_eq!(catalog.bots[0].bot.id, created.bot.id);

    // 1. Test PromptInjector: slash commands are skipped, failed turn rolls back, completed turn
    //    commits, steady-state turn returns None, external edit triggers incremental update.
    let chat_id = ChatId::from("chat-bot-e2e");
    let ws_id = created.bot.workspace_id.clone();
    let injector = Arc::clone(service.turn_context());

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
    let owner_entry = service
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
    let home_dir = service.bot_home_dir(&created.bot.slug).expect("home dir");

    atomic_write_text(
        &home_dir.join(MEMORY_FILE_NAME),
        "# Memory\n\n- Prefers dark theme\n- Learned CI runs on GitHub\n",
    )
    .expect("simulate model edit");

    chat_runtime.host_events().emit(HostEvent::TurnSettled {
        chat_id: chat_id.clone(),
        workspace_id: ws_id.clone(),
        outcome: TurnOutcome::Completed,
        assistant_text: "Done".to_string(),
    });

    // Wait for actor to reconcile MEMORY.md and clear first_run.
    let mut reconciled_ok = false;

    for _ in 0..40 {
        let files = service
            .read_home_files(created.bot.id.clone())
            .await
            .expect("read home");

        let refreshed_bot = service.catalog_snapshot().bots[0].bot.clone();

        if files.memory.contains("- Uses pnpm on Windows")
            && files.memory.contains("- Learned CI runs on GitHub")
            && !refreshed_bot.first_run
        {
            reconciled_ok = true;

            break;
        }

        sleep(Duration::from_millis(25)).await;
    }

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
    let mcp_server = chat_runtime.mcp_server().expect("builtin mcp started");

    let std_ep = mcp_server
        .issue_grant(BuiltinMcpGrant {
            chat_id: ChatId::from("chat-std"),
            workspace_roots: vec![home_dir.clone()],
            allow_file_read: false,
            bot_context: None,
        })
        .expect("std grant");

    let normal_ep = mcp_server
        .issue_grant(BuiltinMcpGrant {
            chat_id: chat_id.clone(),
            workspace_roots: vec![home_dir.clone()],
            allow_file_read: false,
            bot_context: Some(BotMcpContext {
                bot_id: created.bot.id.clone(),
                mode: BotSessionMode::Normal,
            }),
        })
        .expect("normal grant");

    let ro_ep = mcp_server
        .issue_grant(BuiltinMcpGrant {
            chat_id: ChatId::from("chat-ro"),
            workspace_roots: vec![home_dir.clone()],
            allow_file_read: false,
            bot_context: Some(BotMcpContext {
                bot_id: created.bot.id.clone(),
                mode: BotSessionMode::ReadOnly,
            }),
        })
        .expect("ro grant");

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
            BOT_MEMORY_FORGET_TOOL_NAME,
            BOT_ITEM_ADD_TOOL_NAME,
            BOT_ITEM_UPDATE_TOOL_NAME,
        ]
    );

    let forget_resp = post_mcp_loopback_request(
        &normal_ep.url,
        &normal_ep.token,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": BOT_MEMORY_FORGET_TOOL_NAME,
                "arguments": { "entry": "Uses pnpm on Windows" }
            }
        }),
    )
    .await
    .expect("forget call");

    assert_eq!(
        forget_resp["result"]["structuredContent"]["removed"],
        json!(true)
    );

    let history_id = forget_resp["result"]["structuredContent"]["historyEntryId"]
        .as_i64()
        .expect("history id");

    let after_forget = service
        .read_home_files(created.bot.id.clone())
        .await
        .expect("read after forget");

    assert!(!after_forget.memory.contains("Uses pnpm on Windows"));

    // 4. Undo the forget history entry -> restores the forgotten line and appends Undo audit row.
    let undo_entry = service
        .undo_memory_history(created.bot.id.clone(), history_id)
        .await
        .expect("undo forget");

    assert!(undo_entry.summary.starts_with("Undo:"));

    let after_undo = service
        .read_home_files(created.bot.id.clone())
        .await
        .expect("read after undo");

    assert!(after_undo.memory.contains("- Uses pnpm on Windows"));

    let history = service
        .list_memory_history(created.bot.id.clone(), 20)
        .await
        .expect("list history");

    assert!(history.len() >= 3);

    // 5. Save SOUL.md and update Bot name -> refreshes specialty_preview & managed AGENTS.md.
    service
        .save_soul(
            created.bot.id.clone(),
            "# Scout\n\nReviews pull requests and monitors builds.\n".to_string(),
        )
        .await
        .expect("save soul");

    let updated_summary = service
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
    service
        .delete_bot(created.bot.id.clone(), true)
        .await
        .expect("delete bot");

    assert!(service.catalog_snapshot().bots.is_empty());
    assert!(!home_dir.exists());

    service.shutdown().await;
    chat_runtime.shutdown().await;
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

struct WakeRecordingClient {
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    submissions: Arc<Mutex<Vec<String>>>,
    prompt_notify: Arc<Notify>,
}

impl TestAgentClient for WakeRecordingClient {
    fn send_prompt(
        &self,
        _external_chat_id: ExternalChatId,
        submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
        let events_tx = self.events_tx.clone();
        let submissions = Arc::clone(&self.submissions);
        let prompt_notify = Arc::clone(&self.prompt_notify);

        Box::pin(async move {
            submissions.lock().push(submission.text);
            prompt_notify.notify_one();

            let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                delta: "Resuming task".to_string(),
            });

            Ok(PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            })
        })
    }
}

#[tokio::test]
async fn bot_items_mcp_optimistic_lock_attention_and_answer_wakeup_e2e() {
    let (_dir, db, chat_runtime, service, provider_id) = start_test_bot_stack().await;

    let created = service
        .create_bot(CreateBotInput {
            name: "Scout".to_string(),
            description: Some("Handles release checks.".to_string()),
            provider_id: provider_id.clone(),
            model_override: None,
            thought_level_override: None,
            permission_mode: None,
            avatar_emoji: None,
            avatar_color: None,
        })
        .await
        .expect("create bot");

    let bot_id = created.bot.id.clone();
    let home_dir = service.bot_home_dir(&created.bot.slug).expect("home dir");
    let chat_id = ChatId::from("chat-bot-items-live");

    // Seed a live chat belonging to this bot so answering a `NeedsYou` card wakes it directly.
    let provider = default_builtin_providers()
        .into_iter()
        .find(|p| p.id == provider_id)
        .expect("provider");

    let chat_record = ChatRecord {
        chat_id: chat_id.clone(),
        workspace_id: created.bot.workspace_id.clone(),
        provider_id: Some(provider.id.clone()),
        provider_type: provider.ty(),
        external_chat_id: ExternalChatId::from("ext-bot-items"),
        cwd: home_dir.to_string_lossy().into_owned(),
        title: "Scout Home".to_string(),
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
        last_model_id: None,
        last_thought_level: None,
        usage: None,
        plan: Vec::new(),
        backend_meta: ChatBackendMeta::default(),
        created_at_ms: 1,
        updated_at_ms: 1,
        last_activity_at_ms: None,
        archived_at_ms: None,
    };

    let chat_write = chat_record.clone();

    db.write(move |db| db.upsert_chat(&chat_write))
        .await
        .expect("upsert chat");

    let dormant_active = chat_runtime.register_new_local_chat(chat_record, &provider);

    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let submissions = Arc::new(Mutex::new(Vec::new()));
    let prompt_notify = Arc::new(Notify::new());

    let mock_client: SharedAgentClient = Arc::new(WakeRecordingClient {
        events_tx,
        submissions: Arc::clone(&submissions),
        prompt_notify: Arc::clone(&prompt_notify),
    });

    dormant_active.attach_client(
        ExternalChatId::from("ext-bot-items"),
        ClientCapabilities::default(),
        mock_client,
        events_rx,
    );

    let mcp_server = chat_runtime.mcp_server().expect("mcp server");

    let normal_ep = mcp_server
        .issue_grant(BuiltinMcpGrant {
            chat_id: chat_id.clone(),
            workspace_roots: vec![home_dir.clone()],
            allow_file_read: false,
            bot_context: Some(BotMcpContext {
                bot_id: bot_id.clone(),
                mode: BotSessionMode::Normal,
            }),
        })
        .expect("normal grant");

    let ro_ep = mcp_server
        .issue_grant(BuiltinMcpGrant {
            chat_id: ChatId::from("chat-ro-items"),
            workspace_roots: vec![home_dir.clone()],
            allow_file_read: false,
            bot_context: Some(BotMcpContext {
                bot_id: bot_id.clone(),
                mode: BotSessionMode::ReadOnly,
            }),
        })
        .expect("ro grant");

    let mut host_events_rx = chat_runtime.subscribe_host_events();

    // 1. Add item via MCP `bot_item_add`.
    let add_resp = post_mcp_loopback_request(
        &normal_ep.url,
        &normal_ep.token,
        &json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": BOT_ITEM_ADD_TOOL_NAME,
                "arguments": {
                    "title": "Cut v2.0 release",
                    "description": "Verify changelog and tag.",
                    "status": "working",
                    "links": [
                        { "link_type": "pr", "target": "https://example.com/pr/42", "label": "PR #42" }
                    ]
                }
            }
        }),
    )
    .await
    .expect("bot_item_add");

    assert_ne!(add_resp["result"]["isError"], json!(true));
    assert_eq!(add_resp["result"]["structuredContent"]["number"], json!(1));
    assert_eq!(add_resp["result"]["structuredContent"]["version"], json!(1));

    // ReadOnly session can list/show, but cannot add or update.
    let ro_list = post_mcp_loopback_request(
        &ro_ep.url,
        &ro_ep.token,
        &json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": { "name": BOT_ITEM_LIST_TOOL_NAME, "arguments": {} }
        }),
    )
    .await
    .expect("ro bot_item_list");

    assert_eq!(ro_list["result"]["structuredContent"]["count"], json!(1));

    let ro_add = post_mcp_loopback_request(
        &ro_ep.url,
        &ro_ep.token,
        &json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": BOT_ITEM_ADD_TOOL_NAME,
                "arguments": { "title": "Should fail" }
            }
        }),
    )
    .await
    .expect("ro bot_item_add");

    assert_eq!(ro_add["result"]["isError"], json!(true));

    // 2. Move item #1 to `needs_you` with `ask` + `options` -> emits HostAttentionType::QuestionAsked!
    let ask_resp = post_mcp_loopback_request(
        &normal_ep.url,
        &normal_ep.token,
        &json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": {
                "name": BOT_ITEM_UPDATE_TOOL_NAME,
                "arguments": {
                    "number": 1,
                    "expected_version": 1,
                    "status": "needs_you",
                    "ask": "Approve tagging v2.0.0?",
                    "options": ["Approve", "Hold"]
                }
            }
        }),
    )
    .await
    .expect("bot_item_update needs_you");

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
    assert_eq!(service.catalog_snapshot().bots[0].needs_you_count, 1);

    // 3. Stale `expected_version` fails with conflict error via MCP and direct service call.
    let stale_resp = post_mcp_loopback_request(
        &normal_ep.url,
        &normal_ep.token,
        &json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "tools/call",
            "params": {
                "name": BOT_ITEM_UPDATE_TOOL_NAME,
                "arguments": {
                    "number": 1,
                    "expected_version": 1,
                    "comment": "stale comment"
                }
            }
        }),
    )
    .await
    .expect("stale update");

    assert_eq!(stale_resp["result"]["isError"], json!(true));

    let direct_conflict = service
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
    let comment_resp = post_mcp_loopback_request(
        &normal_ep.url,
        &normal_ep.token,
        &json!({
            "jsonrpc": "2.0",
            "id": 15,
            "method": "tools/call",
            "params": {
                "name": BOT_ITEM_UPDATE_TOOL_NAME,
                "arguments": {
                    "number": 1,
                    "expected_version": 2,
                    "comment": "All CI checks passed."
                }
            }
        }),
    )
    .await
    .expect("comment update");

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
    let answer_res = service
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
    assert_eq!(service.catalog_snapshot().bots[0].needs_you_count, 0);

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
    let show_resp = post_mcp_loopback_request(
        &ro_ep.url,
        &ro_ep.token,
        &json!({
            "jsonrpc": "2.0",
            "id": 16,
            "method": "tools/call",
            "params": { "name": BOT_ITEM_SHOW_TOOL_NAME, "arguments": { "number": 1 } }
        }),
    )
    .await
    .expect("bot_item_show");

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

    let dormant_record = ChatRecord {
        chat_id: dormant_chat_id.clone(),
        workspace_id: created.bot.workspace_id.clone(),
        provider_id: Some(provider.id.clone()),
        provider_type: provider.ty(),
        external_chat_id: ExternalChatId::from("ext-dormant-bot"),
        cwd: home_dir.to_string_lossy().into_owned(),
        title: "Dormant Bot Chat".to_string(),
        custom_title: None,
        lifecycle: ChatLifecycle::Open,
        hibernated: true,
        pinned: false,
        chat_type: ChatType::Main,
        parent_chat_id: None,
        forked_from_turn: None,
        forked_from_item_id: None,
        pending_handoff_text: None,
        tab_order: 1,
        last_mode_id: None,
        last_model_id: None,
        last_thought_level: None,
        usage: None,
        plan: Vec::new(),
        backend_meta: ChatBackendMeta::default(),
        created_at_ms: 2,
        updated_at_ms: 2,
        last_activity_at_ms: None,
        archived_at_ms: None,
    };

    db.write(move |db| db.upsert_chat(&dormant_record))
        .await
        .expect("upsert dormant chat");

    let item2 = service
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

    let dormant_answer = service
        .answer_item(BotItemRef::Id(item2.id), "Go".to_string(), Some(1))
        .await
        .expect("answer dormant item");

    assert!(!dormant_answer.woke_live_chat);
    assert_eq!(dormant_answer.wake_chat_id.as_ref(), Some(&dormant_chat_id));

    let next_prefix = service
        .turn_context()
        .prepare_prompt_prefix(&dormant_chat_id, &created.bot.workspace_id, "Continue")
        .await
        .expect("dormant chat prefix includes queued answer note");

    assert!(next_prefix.contains("Owner answered Bot Item #2"));
    assert!(next_prefix.contains("Answer: Go"));

    service.shutdown().await;
    chat_runtime.shutdown().await;
}
