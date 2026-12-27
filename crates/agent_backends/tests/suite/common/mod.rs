pub mod conformance;
pub mod duplex;

use std::fs;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nmd_agent_backends::builtin_registry;
use nmd_base::id::{ChatId, ProviderId, WorkspaceId};
use nmd_chat::active_chat::ActiveChat;
use nmd_chat::agent_client::PermissionDecision;
use nmd_chat::error::ChatError;
use nmd_chat::harness::{HarnessRegistry, HarnessRegistryInit};
use nmd_chat::runtime::{
    AgentClientFactory, ChatRuntime, ChatRuntimeConfig, CreateChatRequest, ForkChatRequest,
    ResumeChatRequest, RewindChatRequest,
};
use nmd_protocol::chat::{
    ChatConfigOption, ChatPhase, ChatSnapshot, RewindChatOutcome, RewindScope, TranscriptItem,
    TurnOutcome, ViewSlots,
};
use nmd_protocol::workspace::WorkspaceType;
use nmd_storage::Database;
use nmd_storage::blob_store::BlobStore;
use nmd_storage::html_render_store::HtmlRenderStore;
use nmd_storage::mcp::McpServerConfig;
use nmd_storage::provider::{HarnessOptions, ProviderConfig, ProviderEnvVar};
use nmd_storage::records::{ChatRecord, WorkspaceConfig};
use tempfile::TempDir;
use tokio::time::{Instant, sleep};

pub const DEFAULT_WAIT: Duration = Duration::from_secs(5);

pub struct BackendTestHarness<S> {
    _temp: TempDir,
    pub workspace_id: WorkspaceId,
    pub workspace_dir: PathBuf,
    pub blobs: Arc<BlobStore>,
    pub html_renders: Arc<HtmlRenderStore>,
    pub runtime: Arc<ChatRuntime>,
    pub provider: ProviderConfig,
    pub state: S,
}

impl<S> BackendTestHarness<S> {
    pub async fn start(
        workspace_id: &str,
        workspace_name: &str,
        default_provider_id: Option<&str>,
        provider: ProviderConfig,
        factory: Arc<dyn AgentClientFactory>,
        coalesce_ms: u64,
        state: S,
    ) -> Self {
        Self::start_inner(
            workspace_id,
            workspace_name,
            default_provider_id,
            provider,
            builtin_registry(HarnessRegistryInit::default()),
            Some(factory),
            coalesce_ms,
            state,
        )
        .await
    }

    pub async fn start_with_registry(
        workspace_id: &str,
        workspace_name: &str,
        default_provider_id: Option<&str>,
        provider: ProviderConfig,
        harnesses: Arc<HarnessRegistry>,
        coalesce_ms: u64,
        state: S,
    ) -> Self {
        Self::start_inner(
            workspace_id,
            workspace_name,
            default_provider_id,
            provider,
            harnesses,
            None,
            coalesce_ms,
            state,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_inner(
        workspace_id: &str,
        workspace_name: &str,
        default_provider_id: Option<&str>,
        provider: ProviderConfig,
        harnesses: Arc<HarnessRegistry>,
        factory: Option<Arc<dyn AgentClientFactory>>,
        coalesce_ms: u64,
        state: S,
    ) -> Self {
        let temp = TempDir::new().expect("temp dir");
        let workspace_dir = temp.path().join("workspace");
        fs::create_dir_all(&workspace_dir).expect("create workspace");
        let db = Database::open(temp.path().join("nmd.sqlite")).expect("open sqlite");

        let blobs = Arc::new(BlobStore::open(temp.path().join("blobs")).expect("open blobs"));
        let html_renders = Arc::new(
            HtmlRenderStore::open(temp.path().join("html-renders")).expect("open renders"),
        );
        let workspace_id = WorkspaceId::from(workspace_id);
        let seed_provider = provider.clone();

        let ws_seed = make_workspace_config(
            workspace_id.clone(),
            workspace_name,
            workspace_dir.to_string_lossy().to_string(),
            Vec::new(),
            default_provider_id,
            1,
        );

        db.write(move |db| {
            db.upsert_provider(&seed_provider, seed_provider.sort_order.into())?;
            db.upsert_workspace(&ws_seed, None)
        })
        .await
        .expect("seed runtime env");

        let mut config =
            ChatRuntimeConfig::new(db, Arc::clone(&blobs), Arc::clone(&html_renders), harnesses);
        config.coalesce_ms = coalesce_ms;
        config.client_factory = factory;
        let runtime = ChatRuntime::start(config).await.expect("start runtime");

        Self {
            _temp: temp,
            workspace_id,
            workspace_dir,
            blobs,
            html_renders,
            runtime,
            provider,
            state,
        }
    }

    pub fn cwd(&self) -> String {
        self.workspace_dir.to_string_lossy().to_string()
    }

    pub async fn create_chat(
        &self,
        title: Option<&str>,
        allow_html_file_read: bool,
    ) -> Arc<ActiveChat> {
        self.create_chat_with_provider(self.provider.clone(), title, allow_html_file_read)
            .await
    }

    pub async fn create_chat_with_provider(
        &self,
        provider: ProviderConfig,
        title: Option<&str>,
        allow_html_file_read: bool,
    ) -> Arc<ActiveChat> {
        self.runtime
            .create_chat(CreateChatRequest {
                workspace_id: self.workspace_id.clone(),
                provider,
                cwd: self.cwd(),
                title: title.map(str::to_string),
                mcp_servers: Vec::new(),
                allow_html_file_read,
                bot_session: None,
            })
            .await
            .expect("create chat")
    }

    pub async fn create_chat_with_mcp(
        &self,
        title: Option<&str>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> Arc<ActiveChat> {
        self.runtime
            .create_chat(CreateChatRequest {
                workspace_id: self.workspace_id.clone(),
                provider: self.provider.clone(),
                cwd: self.cwd(),
                title: title.map(str::to_string),
                mcp_servers,
                allow_html_file_read: false,
                bot_session: None,
            })
            .await
            .expect("create chat with mcp")
    }

    pub async fn resume_chat(
        &self,
        chat_id: ChatId,
        allow_html_file_read: bool,
    ) -> Arc<ActiveChat> {
        self.runtime
            .resume_chat(ResumeChatRequest {
                chat_id,
                provider: self.provider.clone(),
                mcp_servers: Vec::new(),
                allow_html_file_read,
                bot_context: None,
            })
            .await
            .expect("resume chat")
    }

    pub async fn fork_chat(
        &self,
        source_chat_id: ChatId,
        max_seq_inclusive: Option<usize>,
        allow_html_file_read: bool,
    ) -> Arc<ActiveChat> {
        self.runtime
            .fork_chat(ForkChatRequest {
                source_chat_id,
                provider: self.provider.clone(),
                max_seq_inclusive,
                mcp_servers: Vec::new(),
                allow_html_file_read,
            })
            .await
            .expect("fork chat")
    }

    pub async fn rewind_chat(
        &self,
        chat_id: ChatId,
        target_turn: u32,
        scope: RewindScope,
        allow_html_file_read: bool,
    ) -> Result<RewindChatOutcome, ChatError> {
        self.runtime
            .rewind_chat(RewindChatRequest {
                chat_id,
                provider: self.provider.clone(),
                target_turn,
                scope,
                mcp_servers: Vec::new(),
                allow_html_file_read,
            })
            .await
    }

    pub async fn set_additional_dirs(&self, name: &str, additional_dirs: Vec<String>) {
        let ws = make_workspace_config(
            self.workspace_id.clone(),
            name,
            self.cwd(),
            additional_dirs,
            None,
            2,
        );

        self.runtime
            .upsert_workspace(&ws, None)
            .await
            .expect("update workspace with additional_dirs");
    }

    pub async fn set_mode(&self, chat_id: &ChatId, mode: &str) {
        self.runtime
            .set_mode(chat_id, mode.to_string())
            .await
            .unwrap_or_else(|err| panic!("set_mode({mode:?}) failed: {err}"));
    }

    pub async fn set_option(&self, chat_id: &ChatId, id: &str, value: &str) {
        self.runtime
            .set_config_option(chat_id, id.to_string(), value.to_string())
            .await
            .unwrap_or_else(|err| panic!("set_config_option({id:?}, {value:?}) failed: {err}"));
    }

    pub async fn submit(&self, chat_id: &ChatId, prompt: &str) {
        submit_text(&self.runtime, chat_id, prompt).await;
    }

    pub async fn submit_and_wait(
        &self,
        chat: &Arc<ActiveChat>,
        prompt: &str,
        expected_turns: usize,
    ) {
        submit_text(&self.runtime, &chat.chat_id(), prompt).await;
        wait_for_turn_count(chat, expected_turns).await;
        wait_until_phase(chat, ChatPhase::Ready).await;
    }

    pub async fn get_chat(&self, chat_id: &ChatId) -> ChatRecord {
        self.runtime
            .get_chat(chat_id)
            .await
            .expect("load chat record")
            .expect("chat record must exist")
    }

    pub async fn shutdown(&self) {
        self.runtime.shutdown().await;
    }
}

pub fn make_provider(
    id: &str,
    name: &str,
    icon: &str,
    is_builtin: bool,
    sort_order: u32,
    options: HarnessOptions,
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

fn make_workspace_config(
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

pub async fn snapshot(chat: &Arc<ActiveChat>) -> ChatSnapshot {
    chat.attach(None).await.0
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

pub async fn wait_for_slot<T>(
    chat: &Arc<ActiveChat>,
    label: &str,
    mut extract: impl FnMut(&ViewSlots) -> Option<T>,
) -> T {
    let deadline = Instant::now() + DEFAULT_WAIT;

    while Instant::now() < deadline {
        let snap = snapshot(chat).await;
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

pub async fn wait_until_phase(chat: &Arc<ActiveChat>, target: ChatPhase) {
    let deadline = Instant::now() + DEFAULT_WAIT;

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

pub async fn wait_for_turn_count(chat: &Arc<ActiveChat>, expected: usize) {
    wait_until_async(
        &format!("{expected} completed turns"),
        DEFAULT_WAIT,
        || async {
            snapshot(chat)
                .await
                .items
                .iter()
                .filter(|item| matches!(item, TranscriptItem::TurnStatus(_)))
                .count()
                >= expected
        },
    )
    .await;
}

pub async fn submit_text(runtime: &ChatRuntime, chat_id: &ChatId, prompt: &str) {
    runtime
        .submit_prompt(chat_id, prompt.to_string(), Vec::new(), Vec::new())
        .await
        .unwrap_or_else(|err| panic!("submit prompt {prompt:?} failed: {err}"));
}

pub async fn wait_for_assistant_contains(chat: &Arc<ActiveChat>, needle: &str) {
    wait_until_async(
        &format!("assistant message containing {needle:?}"),
        DEFAULT_WAIT,
        || async {
            snapshot(chat).await.items.iter().any(|item| {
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
