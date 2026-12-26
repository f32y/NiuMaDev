pub mod conformance;
pub mod duplex;

use std::fs;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nmd_base::id::{ChatId, ProviderId, WorkspaceId};
use nmd_chat::active_chat::ActiveChat;
use nmd_chat::agent_client::PermissionDecision;
use nmd_chat::runtime::{
    AgentClientFactory, ChatRuntime, ChatRuntimeConfig, CreateChatRequest, ForkChatRequest,
    ResumeChatRequest, RewindChatRequest,
};
use nmd_protocol::chat::{
    ChatConfigOption, ChatPhase, ChatSnapshot, RewindScope, TranscriptItem, TurnOutcome, ViewSlots,
};
use nmd_protocol::workspace::WorkspaceType;
use nmd_storage::Database;
use nmd_storage::blob_store::BlobStore;
use nmd_storage::html_render_store::HtmlRenderStore;
use nmd_storage::provider::{ProviderConfig, ProviderEnvVar, ProviderOptions};
use nmd_storage::records::WorkspaceConfig;
use tempfile::TempDir;
use tokio::time::{Instant, sleep};

pub const DEFAULT_WAIT: Duration = Duration::from_secs(5);

pub struct ChatTestEnv {
    pub temp: TempDir,
    pub workspace_id: WorkspaceId,
    pub workspace_dir: PathBuf,
    pub blobs: Arc<BlobStore>,
    pub html_renders: Arc<HtmlRenderStore>,
    pub runtime: Arc<ChatRuntime>,
}

pub fn make_provider(
    id: &str,
    name: &str,
    icon: &str,
    is_builtin: bool,
    sort_order: u32,
    options: ProviderOptions,
    env: Vec<ProviderEnvVar>,
) -> ProviderConfig {
    ProviderConfig {
        id: ProviderId::from(id),
        name: name.to_string(),
        icon: icon.to_string(),
        accent_color: None,
        enabled: true,
        is_builtin,
        options,
        env,
        models: None,
        prompt_cache_ttl: None,
        sort_order,
    }
}

pub fn make_workspace_config(
    id: WorkspaceId,
    name: &str,
    root_path: String,
    additional_dirs: Vec<String>,
    default_provider_id: Option<&str>,
    updated_at_ms: u64,
) -> WorkspaceConfig {
    WorkspaceConfig {
        id,
        name: name.to_string(),
        root_path,
        additional_dirs,
        trust_policy: None,
        default_provider_id: default_provider_id.map(ProviderId::from),
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1,
        updated_at_ms,
    }
}

pub fn create_chat_req(
    workspace_id: WorkspaceId,
    provider: ProviderConfig,
    cwd: String,
    title: Option<&str>,
) -> CreateChatRequest {
    CreateChatRequest {
        workspace_id,
        provider,
        cwd,
        title: title.map(str::to_string),
        mcp_servers: Vec::new(),
        allow_html_file_read: false,
        bot_session: None,
    }
}

pub fn resume_chat_req(chat_id: ChatId, provider: ProviderConfig) -> ResumeChatRequest {
    ResumeChatRequest {
        chat_id,
        provider,
        mcp_servers: Vec::new(),
        allow_html_file_read: false,
        bot_context: None,
    }
}

pub fn fork_chat_req(
    source_chat_id: ChatId,
    provider: ProviderConfig,
    max_seq_inclusive: Option<usize>,
) -> ForkChatRequest {
    ForkChatRequest {
        source_chat_id,
        provider,
        max_seq_inclusive,
        mcp_servers: Vec::new(),
        allow_html_file_read: false,
    }
}

pub fn rewind_chat_req(
    chat_id: ChatId,
    provider: ProviderConfig,
    target_turn: u32,
    scope: RewindScope,
) -> RewindChatRequest {
    RewindChatRequest {
        chat_id,
        provider,
        target_turn,
        scope,
        mcp_servers: Vec::new(),
        allow_html_file_read: false,
    }
}

pub async fn create_test_chat(
    runtime: &ChatRuntime,
    workspace_id: WorkspaceId,
    provider: ProviderConfig,
    cwd: String,
    title: Option<&str>,
) -> Arc<ActiveChat> {
    runtime
        .create_chat(create_chat_req(workspace_id, provider, cwd, title))
        .await
        .expect("create chat")
}

pub async fn start_runtime_env(
    workspace_id: &str,
    workspace_name: &str,
    default_provider_id: Option<&str>,
    seed_provider: Option<&ProviderConfig>,
    factory: Arc<dyn AgentClientFactory>,
    coalesce_ms: u64,
) -> ChatTestEnv {
    let temp = TempDir::new().expect("temp dir");
    let workspace_dir = temp.path().join("workspace");
    fs::create_dir_all(&workspace_dir).expect("create workspace");
    let db = Database::open(temp.path().join("nmd.sqlite")).expect("open sqlite");

    let blobs = Arc::new(BlobStore::open(temp.path().join("blobs")).expect("open blobs"));
    let html_renders =
        Arc::new(HtmlRenderStore::open(temp.path().join("html-renders")).expect("open renders"));
    let workspace_id = WorkspaceId::from(workspace_id);
    let seed_provider_owned = seed_provider.cloned();

    let ws_seed = make_workspace_config(
        workspace_id.clone(),
        workspace_name,
        workspace_dir.to_string_lossy().to_string(),
        Vec::new(),
        default_provider_id,
        1,
    );

    db.write(move |db| {
        if let Some(provider) = seed_provider_owned.as_ref() {
            db.upsert_provider(provider, provider.sort_order.into())?;
        }
        db.upsert_workspace(&ws_seed, None)
    })
    .await
    .expect("seed runtime env");

    let mut config = ChatRuntimeConfig::new(db, Arc::clone(&blobs), Arc::clone(&html_renders));
    config.coalesce_ms = coalesce_ms;
    config.client_factory = Some(factory);
    let runtime = ChatRuntime::start(config).await.expect("start runtime");

    ChatTestEnv {
        temp,
        workspace_id,
        workspace_dir,
        blobs,
        html_renders,
        runtime,
    }
}

pub async fn upsert_workspace_additional_dirs(
    runtime: &ChatRuntime,
    workspace_id: &WorkspaceId,
    name: &str,
    root: &str,
    additional_dirs: Vec<String>,
) {
    let ws = make_workspace_config(
        workspace_id.clone(),
        name,
        root.to_string(),
        additional_dirs,
        None,
        2,
    );

    runtime
        .upsert_workspace(&ws, None)
        .await
        .expect("update workspace with additional_dirs");
}

pub async fn wait_until(label: &str, limit: Duration, mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;

    while Instant::now() < deadline {
        if predicate() {
            return;
        }
        sleep(Duration::from_millis(10)).await;
    }

    panic!("timed out waiting for {label}");
}

pub async fn wait_until_async<Fut: Future<Output = bool>>(
    label: &str,
    limit: Duration,
    mut predicate: impl FnMut() -> Fut,
) {
    let deadline = Instant::now() + limit;

    while Instant::now() < deadline {
        if predicate().await {
            return;
        }
        sleep(Duration::from_millis(10)).await;
    }

    panic!("timed out waiting for {label}");
}

pub async fn wait_for_phase(chat: &Arc<ActiveChat>, target: ChatPhase, limit: Duration) {
    let deadline = Instant::now() + limit;

    while Instant::now() < deadline {
        if chat.phase() == target {
            return;
        }
        sleep(Duration::from_millis(10)).await;
    }

    panic!(
        "timed out waiting for phase {target:?}, last phase={:?}",
        chat.phase()
    );
}

pub async fn wait_for_turns(chat: &Arc<ActiveChat>, expected: usize, limit: Duration) {
    wait_until_async(&format!("{expected} completed turns"), limit, || async {
        let (snap, _) = chat.attach(None).await;
        snap.items
            .iter()
            .filter(|item| matches!(item, TranscriptItem::TurnStatus(_)))
            .count()
            >= expected
    })
    .await;
}

pub async fn wait_for_slot<T>(
    chat: &Arc<ActiveChat>,
    label: &str,
    mut extract: impl FnMut(&ViewSlots) -> Option<T>,
) -> T {
    let deadline = Instant::now() + DEFAULT_WAIT;

    while Instant::now() < deadline {
        let (snap, _) = chat.attach(None).await;
        if let Some(value) = extract(&snap.slots) {
            return value;
        }
        sleep(Duration::from_millis(10)).await;
    }

    panic!("timed out waiting for {label}");
}

pub async fn wait_for_permission(chat: &Arc<ActiveChat>) -> String {
    wait_for_slot(chat, "pending permission prompt", |slots| {
        slots
            .pending_permissions
            .first()
            .map(|p| p.permission_request_id.clone())
    })
    .await
}

pub async fn wait_for_permission_ne(chat: &Arc<ActiveChat>, previous_id: &str) -> String {
    wait_for_slot(chat, "next permission prompt", |slots| {
        slots
            .pending_permissions
            .first()
            .filter(|p| p.permission_request_id != previous_id)
            .map(|p| p.permission_request_id.clone())
    })
    .await
}

pub async fn wait_for_question(chat: &Arc<ActiveChat>) -> String {
    wait_for_slot(chat, "pending question prompt", |slots| {
        slots
            .pending_questions
            .as_ref()
            .and_then(|list| list.first())
            .map(|p| p.question_request_id.clone())
    })
    .await
}

pub async fn wait_for_url(chat: &Arc<ActiveChat>) -> String {
    wait_for_slot(chat, "pending url prompt", |slots| {
        slots
            .pending_url_elicitations
            .as_ref()
            .and_then(|list| list.first())
            .map(|p| p.elicitation_request_id.clone())
    })
    .await
}

pub async fn wait_until_phase(chat: &Arc<ActiveChat>, target: ChatPhase) {
    wait_for_phase(chat, target, DEFAULT_WAIT).await;
}

pub async fn wait_for_turn_count(chat: &Arc<ActiveChat>, expected_turn_statuses: usize) {
    wait_for_turns(chat, expected_turn_statuses, DEFAULT_WAIT).await;
}

pub async fn submit_and_wait(
    runtime: &ChatRuntime,
    chat: &Arc<ActiveChat>,
    prompt: &str,
    expected_turns: usize,
) {
    runtime
        .submit_prompt(&chat.chat_id(), prompt.to_string(), Vec::new(), Vec::new())
        .await
        .unwrap_or_else(|err| panic!("submit prompt {prompt:?} failed: {err}"));
    wait_for_turn_count(chat, expected_turns).await;
    wait_until_phase(chat, ChatPhase::Ready).await;
}

pub async fn wait_for_assistant_contains(chat: &Arc<ActiveChat>, needle: &str) {
    wait_until_async(
        &format!("assistant message containing {needle:?}"),
        DEFAULT_WAIT,
        || async {
            let (snap, _) = chat.attach(None).await;
            snap.items.iter().any(|item| {
                matches!(item, TranscriptItem::AssistantMessage(msg) if msg.text.contains(needle))
            })
        },
    )
    .await;
}

pub async fn wait_for_title(chat: &Arc<ActiveChat>, expected: &str) {
    wait_until(&format!("title {expected:?}"), DEFAULT_WAIT, || {
        chat.slots().title == expected
    })
    .await;
}

pub fn assistant_text(snap: &ChatSnapshot) -> String {
    snap.items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) => Some(msg.text.as_str()),
            _ => None,
        })
        .collect()
}

pub fn thought_text(snap: &ChatSnapshot) -> String {
    snap.items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::Thought(thought) => Some(thought.text.as_str()),
            _ => None,
        })
        .collect()
}

pub fn turn_assistant_text(snap: &ChatSnapshot, turn: u32) -> &str {
    snap.items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) if msg.turn == turn => Some(msg.text.as_str()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing turn {turn} assistant reply"))
}

pub fn config_value<'a>(opts: &'a [ChatConfigOption], id: &str) -> Option<&'a str> {
    opts.iter()
        .find(|opt| opt.id == id)
        .map(|opt| opt.current_value.as_str())
}

pub fn has_config_value(opts: &[ChatConfigOption], id: &str, value: &str) -> bool {
    config_value(opts, id) == Some(value)
}

pub fn has_turn_outcome(snap: &ChatSnapshot, outcome: TurnOutcome) -> bool {
    snap.items
        .iter()
        .any(|item| matches!(item, TranscriptItem::TurnStatus(status) if status.status == outcome))
}

pub fn select_permission(option_id: &str) -> PermissionDecision {
    PermissionDecision::Selected {
        option_id: option_id.to_string(),
    }
}
