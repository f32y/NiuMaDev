use std::fs;
use std::sync::Arc;
use std::time::Duration;

use nmd_base::id::{BotId, ChatId, ProviderId, WorkspaceId};
use nmd_chat::ChatRuntime;
use nmd_chat::active_chat::PromptInjector;
use nmd_chat::host_events::HostEvent;
use nmd_chat::mcp::{
    BotMcpContext, BuiltinMcpGrant, HTML_RENDER_TOOL_NAME, post_mcp_loopback_request,
};
use nmd_chat::runtime::{
    ChatRuntimeConfig, default_builtin_providers, ensure_default_providers_in_db,
};
use nmd_protocol::bot::{BotActorType, BotRecord, BotRecordPatch, BotSessionMode};
use nmd_protocol::chat::TurnOutcome;
use nmd_storage::Database;
use nmd_storage::blob_store::BlobStore;
use nmd_storage::html_render_store::HtmlRenderStore;
use nmd_storage::secret_cipher::SecretCipher;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::time::sleep;

use crate::home::{
    AGENTS_FILE_NAME, BotHomeFiles, CLAUDE_FILE_NAME, MEMORY_FILE_NAME, MEMORY_TOPICS_DIR,
    SKILLS_DIR, SOUL_FILE_NAME, allocate_unique_slug, atomic_write_text, extract_specialty_preview,
    initialize_bot_home, is_starter_soul, is_valid_bot_slug, resolve_bot_home_dir,
    resolve_home_subpath, slugify_bot_name,
};
use crate::mcp_tools::BOT_MEMORY_FORGET_TOOL_NAME;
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

    assert_eq!(tool_names(&ro_tools), vec![HTML_RENDER_TOOL_NAME]);

    let normal_tools = post_mcp_loopback_request(&normal_ep.url, &normal_ep.token, &list_req)
        .await
        .expect("normal list");

    assert_eq!(
        tool_names(&normal_tools),
        vec![HTML_RENDER_TOOL_NAME, BOT_MEMORY_FORGET_TOOL_NAME]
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
