//! Top-level async runtime facade coordinating SQLite storage, active chat sessions,
//! providers, workspaces, MCP approvals, and host lifecycle events.

pub use self::fork::rename_chat_in_db;
pub use self::providers::{default_builtin_providers, ensure_default_providers_in_db};
pub use crate::client_factory::{
    AgentClientFactory, ClientIdentity, ClientSpawnRequest, DefaultAgentClientFactory,
};

mod external_sync;
mod fork;
mod providers;
mod sessions;

use std::collections::{HashMap, HashSet};
use std::env;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use gpui_tokio::spawn_blocking;
use nmd_base::FieldPatch;
use nmd_base::id::{
    BackgroundTaskId, ChatId, ExternalChatId, McpServerId, ProviderId, SubagentId, WorkspaceId,
};
use nmd_platform::login_env::LoginShellEnv;
use nmd_platform::path::resolve_home_dir;
use nmd_platform::timezone::resolve_local_timezone;
use nmd_protocol::bot::{BotSessionMeta, BotSessionMode};
use nmd_protocol::chat::{
    ArtifactStatus, BlobRef, ChatBackendMeta, ChatPatch, ChatSnapshot, ConversationOutline,
    FileReference, MCP_ALLOW_ALWAYS_OPTION_ID, RewindScope, StoredComposerDraft,
    SubagentStopOutcome, SubagentStreamEvent, SubagentViewSnapshot, ViewSlots,
};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::quota::ProviderQuotaSnapshot;
use nmd_protocol::token_usage::TokenUsageSnapshot;
use nmd_protocol::workspace::{ChatLifecycle, ChatType};
use nmd_storage::blob_store::BlobStore;
use nmd_storage::html_render_store::HtmlRenderStore;
use nmd_storage::mcp::{
    McpServerApproval, McpServerConfig, McpSharedIdleShutdown, PersistedMcpApprovals,
};
use nmd_storage::provider::{ProviderConfig, ProviderModelSettings};
use nmd_storage::records::{
    ChatListFilter, ChatRecord, ChatRecordPatch, TranscriptPage, WorkspaceConfig,
};
use nmd_storage::secret_cipher::SecretCipher;
use nmd_storage::{Database, DbRead, DbWrite, StorageError};
use parking_lot::{Mutex, RwLock};
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{OnceCell, broadcast, watch};
use tokio::time::timeout;
use uuid::Uuid;

use self::fork::{LocalForkOptions, fork_local_chat_in_db_with_options};
use self::sessions::ChatLifecycleState;
use crate::active_chat::{ActiveChat, PromptInjector, RewindChatOutcome};
use crate::agent_client::{
    BoxFuture, ClaudeUsageProbeData, PermissionDecision, QuestionDecision, UrlDecision,
    normalize_chat_title,
};
use crate::client_factory::{
    provider_auto_allow_mcp_in_auto_mode, resolve_provider_debug_log_path,
};
use crate::diff_builder::ensure_items_diffs_precomputed;
use crate::error::ChatError;
use crate::host_events::{HostAttentionEvent, HostEvent, HostEventBus, spawn_chat_event_observer};
use crate::mcp::builtin::SharedBuiltinToolProviders;
use crate::mcp::{
    BotMcpContext, BuiltinMcpServer, BuiltinToolProvider, SharedMcpActorRunner, SharedMcpService,
    SharedMcpStatus, discover_mcp_bridge_binary,
};
use crate::mcp_approvals::McpApprovalStore;
use crate::provider_ops::{EffectiveProviderEnv, apply_driver_dir_env, apply_resolved_env};
use crate::quota::service::CodexRateLimitsPair;
use crate::quota::{
    ProviderQuotaService, QuotaActorRunner, QuotaProbeBackend, QuotaServiceConfig,
    ResolvedQuotaProbeEnv,
};
use crate::subagent_coordinator::{
    SubagentStreamHandle, load_dormant_subagent_page, load_dormant_subagent_snapshot,
};
use crate::thought_level_memory::{
    ModelThoughtLevelMemory, collect_changed_model_thought_level_slugs,
    did_provider_default_thought_level_change,
};
use crate::time::now_ms;
use crate::usage::{
    RefreshTokenUsageOptions, ResolvedTokenUsageContext, TokenUsageActorRunner,
    TokenUsageProbeBackend, TokenUsageService, TokenUsageServiceConfig,
};
use crate::view_publisher::{DEFAULT_COALESCE_MS, DEFAULT_PAGE_SIZE, ViewPublisherConfig};
use crate::workspace::{
    GitBranchReader, McpImportConflictStrategy, McpImportReport, ParsedMcpImport,
    WorkspaceFileIndex, import_mcp_servers_into_db, resolve_effective_mcp_servers,
};

const MAX_HYDRATED_TRANSCRIPT_ITEMS: usize = 50_000;

pub struct ChatRuntimeConfig {
    pub db: Database,
    pub blobs: Arc<BlobStore>,
    pub html_renders: Arc<HtmlRenderStore>,
    pub cipher: Arc<SecretCipher>,
    pub coalesce_ms: u64,
    pub client_identity: ClientIdentity,
    pub mcp_bridge_binary: Option<String>,
    pub discover_mcp_bridge_binary: bool,
    pub debug_log_dir: Option<PathBuf>,
    pub client_factory: Option<Arc<dyn AgentClientFactory>>,
    pub thought_level_memory: Option<Arc<Mutex<ModelThoughtLevelMemory>>>,
    pub initial_mcp_approvals: Option<PersistedMcpApprovals>,
    pub initial_external_sync_monitoring_enabled: Option<bool>,
    pub initial_mcp_shared_idle_shutdown: Option<McpSharedIdleShutdown>,
}

impl ChatRuntimeConfig {
    pub fn new(db: Database, blobs: Arc<BlobStore>, html_renders: Arc<HtmlRenderStore>) -> Self {
        Self {
            db,
            blobs,
            html_renders,
            cipher: Arc::new(SecretCipher::ephemeral()),
            coalesce_ms: DEFAULT_COALESCE_MS,
            client_identity: ClientIdentity::default(),
            mcp_bridge_binary: None,
            discover_mcp_bridge_binary: false,
            debug_log_dir: None,
            client_factory: None,
            thought_level_memory: None,
            initial_mcp_approvals: None,
            initial_external_sync_monitoring_enabled: None,
            initial_mcp_shared_idle_shutdown: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct CreateChatRequest {
    pub workspace_id: WorkspaceId,
    pub provider: ProviderConfig,
    pub cwd: String,
    pub title: Option<String>,
    pub mcp_servers: Vec<McpServerConfig>,
    pub allow_html_file_read: bool,
    pub bot_session: Option<BotSessionMeta>,
}

#[derive(Clone, Debug)]
pub struct ResumeChatRequest {
    pub chat_id: ChatId,
    pub provider: ProviderConfig,
    pub mcp_servers: Vec<McpServerConfig>,
    pub allow_html_file_read: bool,
    pub bot_context: Option<BotMcpContext>,
}

#[derive(Clone, Debug)]
pub struct ForkChatRequest {
    pub source_chat_id: ChatId,
    pub provider: ProviderConfig,
    pub max_seq_inclusive: Option<usize>,
    pub mcp_servers: Vec<McpServerConfig>,
    pub allow_html_file_read: bool,
}

#[derive(Clone, Debug)]
pub struct RewindChatRequest {
    pub chat_id: ChatId,
    pub provider: ProviderConfig,
    pub target_turn: u32,
    pub scope: RewindScope,
    pub mcp_servers: Vec<McpServerConfig>,
    pub allow_html_file_read: bool,
}

/// Top-level runtime host coordinating active chats, SQLite persistence, built-in MCP server,
/// and provider client lifecycle.
pub struct ChatRuntime {
    db: Database,
    blobs: Arc<BlobStore>,
    html_renders: Arc<HtmlRenderStore>,
    cipher: Arc<SecretCipher>,
    mcp_server: OnceCell<Arc<BuiltinMcpServer>>,
    builtin_tool_providers: SharedBuiltinToolProviders,
    prompt_injector: RwLock<Option<Arc<dyn PromptInjector>>>,
    client_factory: Arc<dyn AgentClientFactory>,
    active_chats: Mutex<HashMap<ChatId, Arc<ActiveChat>>>,
    chat_lifecycle_states: Mutex<HashMap<ChatId, ChatLifecycleState>>,
    next_lifecycle_epoch: AtomicU64,
    thought_level_memory: Arc<Mutex<ModelThoughtLevelMemory>>,
    mcp_approvals: Arc<Mutex<McpApprovalStore>>,
    mcp_approvals_rx: watch::Receiver<Arc<[McpServerApproval]>>,
    needs_mcp_approvals_hydrate: AtomicBool,
    needs_external_sync_hydrate: AtomicBool,
    needs_mcp_idle_hydrate: AtomicBool,
    host_events: HostEventBus,
    quota_service: ProviderQuotaService,
    quota_actor_runner: Mutex<Option<QuotaActorRunner>>,
    token_usage_service: TokenUsageService,
    token_usage_actor_runner: Mutex<Option<TokenUsageActorRunner>>,
    shared_mcp_service: SharedMcpService,
    shared_mcp_actor_runner: Mutex<Option<SharedMcpActorRunner>>,
    tokio_handle: Mutex<Option<TokioHandle>>,
    file_index: WorkspaceFileIndex,
    git_branch: GitBranchReader,
    coalesce_ms: AtomicU64,
    external_sync_monitoring_enabled: AtomicBool,
    mcp_bridge_binary: OnceLock<Option<String>>,
    discover_mcp_bridge_binary: bool,
    debug_log_dir: Option<PathBuf>,
}

/// Constructs a default `ChatRecord` for a newly created local conversation without persisting it.
pub fn new_local_chat_record(
    workspace_id: &WorkspaceId,
    provider: &ProviderConfig,
    cwd: String,
    title: Option<&str>,
) -> ChatRecord {
    let now = now_ms();
    let chat_id = ChatId::from(Uuid::new_v4().to_string());
    let resolved_title = title.map(normalize_chat_title).unwrap_or_default();

    ChatRecord {
        chat_id: chat_id.clone(),
        workspace_id: workspace_id.clone(),
        provider_id: Some(provider.id.clone()),
        provider_type: provider.ty(),
        external_chat_id: ExternalChatId::from(format!("local-{}", chat_id.as_str())),
        cwd,
        title: resolved_title,
        custom_title: None,
        lifecycle: ChatLifecycle::Open,
        hibernated: false,
        pinned: false,
        chat_type: ChatType::Main,
        parent_chat_id: None,
        forked_from_turn: None,
        forked_from_item_id: None,
        pending_handoff_text: None,
        tab_order: now as i64,
        last_mode_id: None,
        last_model_id: None,
        last_thought_level: None,
        usage: None,
        plan: Vec::new(),
        backend_meta: ChatBackendMeta::default(),
        created_at_ms: now,
        updated_at_ms: now,
        last_activity_at_ms: None,
        archived_at_ms: None,
    }
}

impl ChatRuntime {
    /// Synchronously constructs an `ChatRuntime` backed by the `Database` actor handle, stores,
    /// and workspace caches without performing any blocking database I/O.
    pub fn new(config: ChatRuntimeConfig) -> Arc<Self> {
        let html_renders = Arc::clone(&config.html_renders);

        let client_identity = config.client_identity;

        let client_factory = config.client_factory.unwrap_or_else(|| {
            Arc::new(DefaultAgentClientFactory::with_client_identity(
                client_identity,
            ))
        });

        let thought_level_memory = config
            .thought_level_memory
            .unwrap_or_else(|| Arc::new(Mutex::new(ModelThoughtLevelMemory::new())));

        let (mcp_approvals, needs_mcp_approvals_hydrate) = match config.initial_mcp_approvals {
            Some(persisted) => (
                Arc::new(Mutex::new(McpApprovalStore::from_persisted(persisted))),
                false,
            ),
            None => (Arc::new(Mutex::new(McpApprovalStore::default())), true),
        };

        let mcp_approvals_rx = mcp_approvals.lock().subscribe();

        let (external_sync_monitoring_enabled, needs_external_sync_hydrate) =
            match config.initial_external_sync_monitoring_enabled {
                Some(enabled) => (enabled, false),
                None => (false, true),
            };

        let (initial_mcp_idle_shutdown, needs_mcp_idle_hydrate) =
            match config.initial_mcp_shared_idle_shutdown {
                Some(policy) => (policy, false),
                None => (McpSharedIdleShutdown::default(), true),
            };

        let (quota_service, quota_actor_runner) = ProviderQuotaService::channel();
        let (token_usage_service, token_usage_actor_runner) = TokenUsageService::channel();
        let (shared_mcp_service, shared_mcp_actor_runner) =
            SharedMcpService::channel(initial_mcp_idle_shutdown);
        let mcp_bridge_binary = OnceLock::new();

        if let Some(binary) = config.mcp_bridge_binary {
            let _ = mcp_bridge_binary.set(Some(binary));
        }

        Arc::new(Self {
            db: config.db,
            blobs: config.blobs,
            html_renders,
            cipher: config.cipher,
            mcp_server: OnceCell::new(),
            builtin_tool_providers: Arc::new(RwLock::new(Vec::new())),
            prompt_injector: RwLock::new(None),
            client_factory,
            active_chats: Mutex::new(HashMap::new()),
            chat_lifecycle_states: Mutex::new(HashMap::new()),
            next_lifecycle_epoch: AtomicU64::new(1),
            thought_level_memory,
            mcp_approvals,
            mcp_approvals_rx,
            needs_mcp_approvals_hydrate: AtomicBool::new(needs_mcp_approvals_hydrate),
            needs_external_sync_hydrate: AtomicBool::new(needs_external_sync_hydrate),
            needs_mcp_idle_hydrate: AtomicBool::new(needs_mcp_idle_hydrate),
            host_events: HostEventBus::new(),
            quota_service,
            quota_actor_runner: Mutex::new(Some(quota_actor_runner)),
            token_usage_service,
            token_usage_actor_runner: Mutex::new(Some(token_usage_actor_runner)),
            shared_mcp_service,
            shared_mcp_actor_runner: Mutex::new(Some(shared_mcp_actor_runner)),
            tokio_handle: Mutex::new(TokioHandle::try_current().ok()),
            file_index: WorkspaceFileIndex::default(),
            git_branch: GitBranchReader::new(),
            coalesce_ms: AtomicU64::new(config.coalesce_ms),
            external_sync_monitoring_enabled: AtomicBool::new(external_sync_monitoring_enabled),
            mcp_bridge_binary,
            discover_mcp_bridge_binary: config.discover_mcp_bridge_binary,
            debug_log_dir: config.debug_log_dir,
        })
    }

    /// Starts async background services (the built-in MCP server, Tokio handle propagation, and
    /// deferred startup state hydration) for a runtime constructed via [`Self::new`]. Safe to call
    /// multiple times.
    pub async fn start_services(self: &Arc<Self>) -> Result<(), ChatError> {
        let hydrate_mcp = self
            .needs_mcp_approvals_hydrate
            .swap(false, Ordering::AcqRel);
        let hydrate_sync = self
            .needs_external_sync_hydrate
            .swap(false, Ordering::AcqRel);
        let hydrate_mcp_idle = self.needs_mcp_idle_hydrate.swap(false, Ordering::AcqRel);

        if (hydrate_mcp || hydrate_sync || hydrate_mcp_idle)
            && let Ok((loaded_mcp, loaded_sync, loaded_mcp_idle)) = self
                .db
                .read(move |db| {
                    let mcp = hydrate_mcp.then(|| match db.get_mcp_approvals() {
                        Ok(persisted) => persisted,
                        Err(error) => {
                            tracing::warn!(%error, "failed to load persisted mcp_approvals; starting empty");
                            PersistedMcpApprovals::default()
                        }
                    });

                    let prefs = (hydrate_sync || hydrate_mcp_idle)
                        .then(|| db.get_preferences().ok())
                        .flatten();

                    let sync = hydrate_sync.then(|| {
                        prefs
                            .as_ref()
                            .is_some_and(|p| p.monitor_external_session_changes)
                    });

                    let mcp_idle = hydrate_mcp_idle.then(|| {
                        prefs
                            .as_ref()
                            .map(|p| p.mcp_shared_idle_shutdown)
                            .unwrap_or_default()
                    });

                    Ok((mcp, sync, mcp_idle))
                })
                .await
        {
            if let Some(persisted) = loaded_mcp {
                self.mcp_approvals.lock().replace_with_persisted(persisted);
            }
            if let Some(enabled) = loaded_sync {
                self.set_external_sync_monitoring_enabled(enabled);
            }
            if let Some(policy) = loaded_mcp_idle {
                self.set_mcp_shared_idle_shutdown(policy);
            }
        }

        if let Ok(handle) = TokioHandle::try_current() {
            *self.tokio_handle.lock() = Some(handle.clone());
            let chats: Vec<Arc<ActiveChat>> = self.active_chats.lock().values().cloned().collect();
            for active in chats {
                active.set_tokio_handle(Some(handle.clone()));
                self.ensure_chat_event_observer(&active, Some(handle.clone()));
            }
        }

        if self.discover_mcp_bridge_binary && self.mcp_bridge_binary.get().is_none() {
            let discovered = spawn_blocking(discover_mcp_bridge_binary)
                .await
                .ok()
                .flatten();
            let _ = self.mcp_bridge_binary.set(discovered);
        }

        let _ = self.ensure_mcp_server().await?;

        if let Some(runner) = self.quota_actor_runner.lock().take() {
            let backend: Arc<dyn QuotaProbeBackend> = Arc::new(RuntimeQuotaBackend {
                runtime: Arc::downgrade(self),
            });
            let host_events = self.host_events.clone();
            tokio::spawn(runner.run(backend, host_events, QuotaServiceConfig::default()));
        }

        if let Some(runner) = self.token_usage_actor_runner.lock().take() {
            let backend: Arc<dyn TokenUsageProbeBackend> = Arc::new(RuntimeTokenUsageBackend);
            tokio::spawn(runner.run(backend, TokenUsageServiceConfig::default()));
        }

        self.ensure_shared_mcp_actor_started();

        Ok(())
    }

    pub async fn start(config: ChatRuntimeConfig) -> Result<Arc<Self>, ChatError> {
        let runtime = Self::new(config);
        runtime.start_services().await?;
        Ok(runtime)
    }

    async fn ensure_mcp_server(&self) -> Result<Arc<BuiltinMcpServer>, ChatError> {
        let server = self
            .mcp_server
            .get_or_try_init(|| {
                BuiltinMcpServer::start_with_providers(
                    Arc::clone(&self.html_renders),
                    Arc::clone(&self.builtin_tool_providers),
                )
            })
            .await?;

        Ok(Arc::clone(server))
    }

    /// Registers an additional built-in MCP tool provider exposed through the loopback MCP server.
    pub fn register_builtin_tool_provider(&self, provider: Arc<dyn BuiltinToolProvider>) {
        self.builtin_tool_providers.write().push(provider);
    }

    /// Sets or clears the optional invisible prompt injector for all current and future chats.
    pub fn set_prompt_injector(&self, injector: Option<Arc<dyn PromptInjector>>) {
        *self.prompt_injector.write() = injector.clone();
        let chats: Vec<Arc<ActiveChat>> = self.active_chats.lock().values().cloned().collect();
        for chat in chats {
            chat.set_prompt_injector(injector.clone());
        }
    }

    /// Publishes an attention event onto the host event bus (desktop alerts and remote push).
    pub fn emit_attention(&self, event: HostAttentionEvent) {
        self.host_events.emit(HostEvent::Attention(Box::new(event)));
    }

    pub(super) fn ensure_shared_mcp_actor_started(&self) {
        if let Some(runner) = self.shared_mcp_actor_runner.lock().take() {
            tokio::spawn(runner.run());
        }
    }

    fn revoke_mcp_chat(&self, chat_id: &ChatId) {
        if let Some(server) = self.mcp_server.get() {
            server.revoke_chat(chat_id);
        }
        self.shared_mcp_service.release_chat(chat_id);
    }

    pub(super) fn resolved_mcp_bridge_binary(&self) -> Option<String> {
        self.mcp_bridge_binary.get().and_then(Clone::clone)
    }

    pub fn stream_coalesce_ms(&self) -> u64 {
        self.coalesce_ms.load(Ordering::Relaxed)
    }

    /// Returns a snapshot of all currently loaded `ActiveChat` hosts indexed by chat ID.
    pub fn active_chats_snapshot(&self) -> Vec<(ChatId, Arc<ActiveChat>)> {
        self.active_chats
            .lock()
            .iter()
            .map(|(id, chat)| (id.clone(), Arc::clone(chat)))
            .collect()
    }

    pub fn is_external_sync_monitoring_enabled(&self) -> bool {
        self.external_sync_monitoring_enabled
            .load(Ordering::Relaxed)
    }

    /// Toggles background external-session change monitoring for all active and future chats.
    /// Turning it off aborts pending follow-up timers; turning it on baselines live sessions so
    /// turns completed while disabled do not trigger false alerts.
    pub fn set_external_sync_monitoring_enabled(&self, enabled: bool) {
        if self
            .external_sync_monitoring_enabled
            .swap(enabled, Ordering::Relaxed)
            == enabled
        {
            return;
        }

        let chats: Vec<Arc<ActiveChat>> = self.active_chats.lock().values().cloned().collect();

        for active in &chats {
            active.set_external_sync_monitoring_enabled(enabled);
        }

        if enabled && let Some(rt_handle) = self.resolve_tokio_handle() {
            let live_chats: Vec<Arc<ActiveChat>> = chats
                .into_iter()
                .filter(|active| active.is_live())
                .collect();

            if !live_chats.is_empty() {
                rt_handle.spawn(async move {
                    for active in live_chats {
                        if active.is_external_sync_monitoring_enabled() && active.is_live() {
                            active.record_local_external_write_and_followup(true).await;
                        }
                    }
                });
            }
        }
    }

    /// Updates the streaming patch coalesce window for all live chats and future sessions.
    pub fn set_stream_coalesce_ms(&self, coalesce_ms: u64) {
        if self.coalesce_ms.swap(coalesce_ms, Ordering::Relaxed) == coalesce_ms {
            return;
        }

        let chats: Vec<Arc<ActiveChat>> = self.active_chats.lock().values().cloned().collect();

        for chat in chats {
            chat.set_coalesce_ms(coalesce_ms);
        }
    }

    pub fn db(&self) -> &Database {
        &self.db
    }

    pub fn blobs(&self) -> &Arc<BlobStore> {
        &self.blobs
    }

    pub fn html_renders(&self) -> &Arc<HtmlRenderStore> {
        &self.html_renders
    }

    pub fn host_events(&self) -> &HostEventBus {
        &self.host_events
    }

    pub fn subscribe_host_events(&self) -> broadcast::Receiver<HostEvent> {
        self.host_events.subscribe()
    }

    /// Lock-free read of the latest cached provider subscription quotas.
    pub fn get_provider_quotas(&self) -> Vec<ProviderQuotaSnapshot> {
        self.quota_service.get_quotas()
    }

    /// Subscribes to provider subscription quota snapshots.
    pub fn subscribe_provider_quotas(&self) -> watch::Receiver<Vec<ProviderQuotaSnapshot>> {
        self.quota_service.subscribe()
    }

    /// Refreshes subscription quotas for one or all supported providers.
    pub async fn refresh_provider_quota(
        &self,
        provider_id: Option<ProviderId>,
        force: bool,
    ) -> Result<Vec<ProviderQuotaSnapshot>, ChatError> {
        self.quota_service.refresh_quota(provider_id, force).await
    }

    /// Reconciles cached subscription quotas against the latest provider catalog.
    pub fn sync_quota_providers(&self, providers: Vec<ProviderConfig>) {
        self.quota_service.sync_providers(providers);
    }

    /// Lock-free read of the latest in-memory ccusage token usage snapshot.
    pub fn get_token_usage(&self) -> TokenUsageSnapshot {
        self.token_usage_service.get_snapshot()
    }

    /// Subscribes to live ccusage token usage snapshot updates.
    pub fn subscribe_token_usage(&self) -> watch::Receiver<TokenUsageSnapshot> {
        self.token_usage_service.subscribe()
    }

    /// Refreshes local token usage via headless `npx ccusage@latest`.
    pub async fn refresh_token_usage(
        &self,
        options: RefreshTokenUsageOptions,
    ) -> Result<TokenUsageSnapshot, ChatError> {
        self.token_usage_service.refresh(options).await
    }

    fn resolve_tokio_handle(&self) -> Option<TokioHandle> {
        TokioHandle::try_current()
            .ok()
            .or_else(|| self.tokio_handle.lock().clone())
    }

    fn ensure_chat_event_observer(
        &self,
        active: &Arc<ActiveChat>,
        runtime_handle: Option<TokioHandle>,
    ) {
        let Some(handle) = runtime_handle.or_else(|| self.resolve_tokio_handle()) else {
            return;
        };
        if active.claim_host_observer_slot() {
            spawn_chat_event_observer(Arc::clone(active), self.host_events.clone(), Some(handle));
        }
    }

    fn register_active_chat(&self, chat_id: ChatId, active: Arc<ActiveChat>) {
        let handle = self.resolve_tokio_handle();
        active.set_tokio_handle(handle.clone());
        self.ensure_chat_event_observer(&active, handle);

        self.active_chats.lock().insert(chat_id.clone(), active);
        self.host_events
            .emit(HostEvent::ChatSummaryChanged { chat_id });
    }

    pub fn cipher(&self) -> &Arc<SecretCipher> {
        &self.cipher
    }

    pub fn mcp_server(&self) -> Option<&Arc<BuiltinMcpServer>> {
        self.mcp_server.get()
    }

    pub fn file_index(&self) -> &WorkspaceFileIndex {
        &self.file_index
    }

    pub fn thought_level_memory(&self) -> &Arc<Mutex<ModelThoughtLevelMemory>> {
        &self.thought_level_memory
    }

    /// Lock-free snapshot of currently always-allowed MCP servers.
    pub fn always_allowed_mcp_servers(&self) -> Arc<[McpServerApproval]> {
        Arc::clone(&*self.mcp_approvals_rx.borrow())
    }

    /// Lock-free snapshot of runtime status for managed/shared MCP servers.
    pub fn shared_mcp_statuses(&self) -> Arc<[SharedMcpStatus]> {
        self.shared_mcp_service.statuses()
    }

    /// Lock-free subscription to managed/shared MCP server status updates.
    pub fn subscribe_shared_mcp_statuses(&self) -> watch::Receiver<Arc<[SharedMcpStatus]>> {
        self.shared_mcp_service.subscribe()
    }

    pub async fn start_shared_mcp_server(
        &self,
        server: McpServerConfig,
        cwd: Option<PathBuf>,
    ) -> Result<SharedMcpStatus, ChatError> {
        self.ensure_shared_mcp_actor_started();
        self.shared_mcp_service.start_server(server, cwd).await
    }

    pub async fn stop_shared_mcp_server(&self, server_id: &McpServerId) {
        self.shared_mcp_service.stop_server(server_id).await;
    }

    pub async fn restart_shared_mcp_server(
        &self,
        server: McpServerConfig,
        cwd: Option<PathBuf>,
    ) -> Result<SharedMcpStatus, ChatError> {
        self.ensure_shared_mcp_actor_started();
        self.shared_mcp_service.restart_server(server, cwd).await
    }

    pub fn invalidate_shared_mcp_server(&self, server_id: &McpServerId) {
        self.shared_mcp_service.invalidate_server(server_id);
    }

    pub fn set_mcp_shared_idle_shutdown(&self, policy: McpSharedIdleShutdown) {
        self.shared_mcp_service.set_idle_shutdown(policy);
    }

    /// Lock-free subscription to always-allowed MCP server approval updates.
    pub fn subscribe_mcp_approvals(&self) -> watch::Receiver<Arc<[McpServerApproval]>> {
        self.mcp_approvals_rx.clone()
    }

    pub fn list_always_allowed_mcp_servers(&self) -> Vec<McpServerApproval> {
        self.always_allowed_mcp_servers().to_vec()
    }

    pub async fn revoke_mcp_server_approval(&self, server_name: &str) -> Result<bool, ChatError> {
        let (removed, persisted) = {
            let mut store = self.mcp_approvals.lock();
            let removed = store.revoke_always_allow(server_name);
            (removed, removed.then(|| store.to_persisted()))
        };

        if let Some(persisted) = persisted {
            let now = now_ms();
            self.db
                .write(move |db| db.set_mcp_approvals(&persisted, now))
                .await?;
        }

        let chats: Vec<Arc<ActiveChat>> = self.active_chats.lock().values().cloned().collect();

        for chat in chats {
            chat.revoke_session_mcp_server(server_name);
        }

        Ok(removed)
    }

    pub async fn clear_all_mcp_server_approvals(&self) -> Result<bool, ChatError> {
        let (cleared, persisted) = {
            let mut store = self.mcp_approvals.lock();
            let cleared = store.clear_all();
            (cleared, cleared.then(|| store.to_persisted()))
        };

        if let Some(persisted) = persisted {
            let now = now_ms();
            self.db
                .write(move |db| db.set_mcp_approvals(&persisted, now))
                .await?;
        }

        let chats: Vec<Arc<ActiveChat>> = self.active_chats.lock().values().cloned().collect();

        for chat in chats {
            chat.clear_session_mcp_servers();
        }

        Ok(cleared)
    }

    /// Propagates the Antigravity `auto_allow_mcp_in_auto_mode` toggle to all active chats
    /// using `provider`.
    pub fn sync_provider_mcp_auto_allow(&self, provider: &ProviderConfig) {
        let enabled = provider_auto_allow_mcp_in_auto_mode(provider);

        let chats: Vec<Arc<ActiveChat>> = self
            .active_chats
            .lock()
            .values()
            .filter(|chat| chat.provider_id() == provider.id)
            .cloned()
            .collect();

        for chat in chats {
            chat.set_auto_allow_mcp_in_auto_mode(enabled);
        }
    }

    /// Invalidates cross-chat and per-chat sticky thought-level entries affected by a provider
    /// settings change so explicit provider defaults immediately take effect on future switches.
    pub fn invalidate_thought_level_memory_on_provider_update(
        &self,
        provider_id: &ProviderId,
        previous: Option<&ProviderModelSettings>,
        next: Option<&ProviderModelSettings>,
    ) {
        if did_provider_default_thought_level_change(previous, next) {
            self.thought_level_memory
                .lock()
                .clear_for_provider(provider_id);

            let chats: Vec<Arc<ActiveChat>> = self
                .active_chats
                .lock()
                .values()
                .filter(|chat| &chat.provider_id() == provider_id)
                .cloned()
                .collect();

            for chat in chats {
                chat.clear_all_session_sticky_thought_levels();
            }

            return;
        }

        let changed_slugs = collect_changed_model_thought_level_slugs(previous, next);

        if changed_slugs.is_empty() {
            return;
        }

        {
            let mut memory = self.thought_level_memory.lock();
            for slug in &changed_slugs {
                memory.clear_for_model(provider_id, slug);
            }
        }

        let chats: Vec<Arc<ActiveChat>> = self
            .active_chats
            .lock()
            .values()
            .filter(|chat| &chat.provider_id() == provider_id)
            .cloned()
            .collect();

        for chat in chats {
            for slug in &changed_slugs {
                chat.clear_session_sticky_thought_level(slug);
            }
        }
    }

    pub fn git_branch(&self) -> &GitBranchReader {
        &self.git_branch
    }

    pub(super) fn write_detached_and_emit<F>(&self, write_op: F, event: HostEvent)
    where
        F: FnOnce(&mut DbWrite<'_>) -> Result<bool, StorageError> + Send + 'static,
    {
        let host_events = self.host_events.clone();

        self.db.write_detached(move |db| {
            if write_op(db)? {
                host_events.emit(event);
            }
            Ok(())
        });
    }

    pub async fn list_workspaces(&self) -> Result<Vec<WorkspaceConfig>, ChatError> {
        Ok(self.db.read(|db| db.list_workspaces()).await?)
    }

    pub async fn upsert_workspace(
        &self,
        workspace: &WorkspaceConfig,
        sort_order: Option<i64>,
    ) -> Result<(), ChatError> {
        let ws = workspace.clone();
        self.db
            .write(move |db| db.upsert_workspace(&ws, sort_order))
            .await?;
        self.file_index.invalidate(Some(&workspace.id));
        self.host_events.emit(HostEvent::WorkspacesChanged);

        Ok(())
    }

    /// Enqueues a workspace upsert in FIFO DB order and emits `HostEvent::WorkspacesChanged`
    /// only after SQLite commits.
    pub fn upsert_workspace_detached(&self, workspace: WorkspaceConfig) {
        let workspace_id = workspace.id.clone();

        self.write_detached_and_emit(
            move |db| {
                db.upsert_workspace(&workspace, None)?;
                Ok(true)
            },
            HostEvent::WorkspacesChanged,
        );

        self.file_index.invalidate(Some(&workspace_id));
    }

    pub async fn delete_workspace(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Vec<ChatId>, ChatError> {
        self.file_index.invalidate(Some(workspace_id));
        let ws_id = workspace_id.clone();

        let deleted_chats = self.db.write(move |db| db.delete_workspace(&ws_id)).await?;

        for chat_id in &deleted_chats {
            self.close_chat_without_db(chat_id, false).await;
        }

        self.host_events.emit(HostEvent::WorkspacesChanged);

        for chat_id in &deleted_chats {
            self.host_events.emit(HostEvent::ChatDeleted {
                chat_id: chat_id.clone(),
            });
        }

        Ok(deleted_chats)
    }

    /// Enqueues a workspace delete in FIFO DB order and emits `HostEvent::WorkspacesChanged` plus
    /// `HostEvent::ChatDeleted` only after SQLite commits.
    pub fn delete_workspace_detached(
        &self,
        workspace_id: &WorkspaceId,
        extra_chat_ids: Vec<ChatId>,
    ) {
        self.file_index.invalidate(Some(workspace_id));
        let ws_id = workspace_id.clone();
        let host_events = self.host_events.clone();

        self.db.write_detached(move |db| {
            let deleted_chats = db.delete_workspace(&ws_id)?;
            host_events.emit(HostEvent::WorkspacesChanged);

            let mut emitted: HashSet<ChatId> = deleted_chats.into_iter().collect();
            emitted.extend(extra_chat_ids);

            for chat_id in emitted {
                host_events.emit(HostEvent::ChatDeleted { chat_id });
            }

            Ok(())
        });
    }

    /// Soft-removes a workspace while retaining its data in SQLite, emitting
    /// `HostEvent::WorkspacesChanged` only after commit.
    pub fn remove_workspace_keep_data_detached(
        &self,
        workspace_id: &WorkspaceId,
        removed_at_ms: u64,
    ) {
        self.file_index.invalidate(Some(workspace_id));
        let ws_id = workspace_id.clone();

        self.write_detached_and_emit(
            move |db| {
                let _ = db.remove_workspace_keep_data(&ws_id, removed_at_ms)?;
                Ok(true)
            },
            HostEvent::WorkspacesChanged,
        );
    }

    /// Restores a previously soft-removed workspace and runs a read-only hydration closure on the
    /// same writer pass, invalidating caches and emitting `HostEvent::WorkspacesChanged` after commit.
    pub async fn restore_workspace_with<T, F>(
        &self,
        workspace: WorkspaceConfig,
        hydrate: F,
    ) -> Result<T, ChatError>
    where
        T: Send + 'static,
        F: FnOnce(DbRead<'_>, &WorkspaceId, &SecretCipher) -> Result<T, StorageError>
            + Send
            + 'static,
    {
        let workspace_id = workspace.id.clone();
        let cipher = Arc::clone(&self.cipher);

        let hydrated = self
            .db
            .write(move |db| {
                let _ = db.restore_workspace(&workspace)?;
                hydrate(db.read(), &workspace.id, &cipher)
            })
            .await?;

        self.file_index.invalidate(Some(&workspace_id));
        self.host_events.emit(HostEvent::WorkspacesChanged);

        Ok(hydrated)
    }

    pub async fn effective_mcp_servers(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Vec<McpServerConfig>, ChatError> {
        let cipher = Arc::clone(&self.cipher);

        let all = self.db.read(move |db| db.list_mcp_servers(&cipher)).await?;
        Ok(resolve_effective_mcp_servers(&all, workspace_id))
    }

    pub fn upsert_mcp_server_detached(&self, server: McpServerConfig) {
        self.invalidate_shared_mcp_server(&server.id);
        let cipher = Arc::clone(&self.cipher);
        self.db
            .write_detached(move |db| db.upsert_mcp_server(&server, &cipher));
    }

    pub fn delete_mcp_server_detached(&self, server_id: &McpServerId) {
        self.invalidate_shared_mcp_server(server_id);
        let server_id = server_id.clone();
        self.db.write_detached(move |db| {
            let _ = db.delete_mcp_server(&server_id)?;
            Ok(())
        });
    }

    pub async fn import_mcp_servers(
        &self,
        incoming: ParsedMcpImport,
        strategy: McpImportConflictStrategy,
    ) -> Result<McpImportReport, ChatError> {
        let cipher = Arc::clone(&self.cipher);

        let report = self
            .db
            .try_write(move |db| import_mcp_servers_into_db(db, &cipher, incoming, strategy))
            .await?;

        if report.updated_count > 0 {
            for srv in &report.servers {
                self.invalidate_shared_mcp_server(&srv.id);
            }
        }

        Ok(report)
    }

    pub fn get_active_chat(&self, chat_id: &ChatId) -> Option<Arc<ActiveChat>> {
        self.active_chats.lock().get(chat_id).cloned()
    }

    pub fn is_chat_live(&self, chat_id: &ChatId) -> bool {
        self.get_active_chat(chat_id)
            .is_some_and(|active| active.is_live())
    }

    pub fn chat_slots(&self, chat_id: &ChatId) -> Option<ViewSlots> {
        self.get_active_chat(chat_id).map(|active| active.slots())
    }

    pub fn chat_snapshot(
        &self,
        chat_id: &ChatId,
        page_size: Option<usize>,
    ) -> Option<ChatSnapshot> {
        self.get_active_chat(chat_id)
            .map(|active| active.snapshot(page_size))
    }

    pub fn chat_patches_since(
        &self,
        chat_id: &ChatId,
        from_revision: u64,
    ) -> Option<Vec<ChatPatch>> {
        self.get_active_chat(chat_id)
            .and_then(|active| active.patches_since(from_revision))
    }

    pub fn attach_chat_since(
        &self,
        chat_id: &ChatId,
        from_revision: u64,
    ) -> Option<(Vec<ChatPatch>, u64, broadcast::Receiver<ChatPatch>)> {
        self.get_active_chat(chat_id)
            .and_then(|active| active.attach_since(from_revision))
    }

    pub fn subscribe_subagent_events(
        &self,
        chat_id: &ChatId,
    ) -> Option<broadcast::Receiver<SubagentStreamEvent>> {
        self.get_active_chat(chat_id)
            .map(|active| active.subscribe_subagent_events())
    }

    pub async fn set_draft(
        &self,
        chat_id: &ChatId,
        draft: &StoredComposerDraft,
    ) -> Result<(), ChatError> {
        let chat_id = chat_id.clone();
        let draft = draft.clone();
        let now = now_ms();
        self.db
            .write(move |db| db.set_draft(&chat_id, &draft, now))
            .await?;

        Ok(())
    }

    pub fn is_chat_locally_active(&self, chat_id: &ChatId, check_now_ms: u64) -> bool {
        self.get_active_chat(chat_id)
            .is_some_and(|active| active.is_likely_local_external_write(check_now_ms))
    }

    pub async fn get_chat(&self, chat_id: &ChatId) -> Result<Option<ChatRecord>, ChatError> {
        let chat_id = chat_id.clone();
        Ok(self.db.read(move |db| db.get_chat(&chat_id)).await?)
    }

    pub async fn list_chats(&self, filter: &ChatListFilter) -> Result<Vec<ChatRecord>, ChatError> {
        let filter = filter.clone();
        Ok(self.db.read(move |db| db.list_chats(&filter)).await?)
    }

    /// Creates a persisted local chat record immediately without launching the CLI yet.
    pub async fn create_local_chat(
        &self,
        workspace_id: &WorkspaceId,
        provider: &ProviderConfig,
        cwd: String,
        title: Option<String>,
    ) -> Result<ChatRecord, ChatError> {
        let record = new_local_chat_record(workspace_id, provider, cwd, title.as_deref());
        self.persist_local_chat(&record).await?;
        Ok(record)
    }

    /// Persists an already-constructed local chat record to SQLite and emits
    /// `HostEvent::ChatSummaryChanged` after commit.
    pub async fn persist_local_chat(&self, record: &ChatRecord) -> Result<(), ChatError> {
        let record_for_write = record.clone();
        self.db
            .write(move |db| db.upsert_chat(&record_for_write))
            .await?;
        self.host_events.emit(HostEvent::ChatSummaryChanged {
            chat_id: record.chat_id.clone(),
        });

        Ok(())
    }

    /// Enqueues persistence of a lazily created local chat record in FIFO DB order and emits
    /// `HostEvent::ChatSummaryChanged` only after SQLite commits.
    pub fn persist_local_chat_detached(&self, record: ChatRecord) {
        let chat_id = record.chat_id.clone();

        self.write_detached_and_emit(
            move |db| {
                db.upsert_chat(&record)?;
                Ok(true)
            },
            HostEvent::ChatSummaryChanged { chat_id },
        );
    }

    /// Duplicates a persisted chat record and its transcript history up to an optional turn
    /// without requiring a live CLI, generating a context handoff digest for the forked branch.
    pub async fn fork_local_chat(
        &self,
        source_chat_id: &ChatId,
        title: Option<String>,
        up_to_turn: Option<u32>,
    ) -> Result<ChatRecord, ChatError> {
        self.fork_local_chat_internal(source_chat_id, title, up_to_turn, None, true)
            .await
    }

    /// Creates a `ChatType::Side` conversation branched from `source_chat_id` without interrupting
    /// a running source chat. Does not copy parent transcript rows into the side chat; context is
    /// inherited via native fork (when idle and supported) or a read-only `ChatType::Side` digest.
    pub async fn create_side_chat(
        &self,
        source_chat_id: &ChatId,
        title: Option<String>,
    ) -> Result<ChatRecord, ChatError> {
        self.fork_local_chat_internal(source_chat_id, title, None, Some(ChatType::Side), false)
            .await
    }

    /// Promotes a `ChatType::Side` chat into a regular `ChatType::Main` conversation.
    pub async fn promote_side_chat(
        &self,
        side_chat_id: &ChatId,
    ) -> Result<Option<ChatRecord>, ChatError> {
        let chat_id_write = side_chat_id.clone();
        let now = now_ms();

        let updated = self
            .db
            .write(move |db| {
                let patch = ChatRecordPatch {
                    chat_type: Some(ChatType::Main),
                    lifecycle: Some(ChatLifecycle::Open),
                    hibernated: Some(false),
                    archived_at_ms: FieldPatch::Clear,
                    updated_at_ms: Some(now),
                    ..ChatRecordPatch::default()
                };

                db.update_chat(&chat_id_write, &patch)
            })
            .await?;

        if updated.is_some() {
            self.host_events.emit(HostEvent::ChatSummaryChanged {
                chat_id: side_chat_id.clone(),
            });
        }

        Ok(updated)
    }

    async fn fork_local_chat_internal(
        &self,
        source_chat_id: &ChatId,
        title: Option<String>,
        up_to_turn: Option<u32>,
        target_chat_kind: Option<ChatType>,
        copy_transcript: bool,
    ) -> Result<ChatRecord, ChatError> {
        let mut allow_native_fork = true;

        if let Some(active) = self.get_active_chat(source_chat_id)
            && active.is_live()
        {
            allow_native_fork = !active.phase().is_working();
            active.checkpoint_to_storage().await;
        }

        let source_id = source_chat_id.clone();

        let record = self
            .db
            .write(move |db| {
                Ok(fork_local_chat_in_db_with_options(
                    db,
                    &source_id,
                    LocalForkOptions {
                        title,
                        up_to_turn,
                        max_seq_inclusive: None,
                        allow_native_fork,
                        target_chat_type: target_chat_kind,
                        target_provider: None,
                        copy_transcript,
                    },
                ))
            })
            .await??;

        self.host_events.emit(HostEvent::ChatSummaryChanged {
            chat_id: record.chat_id.clone(),
        });

        Ok(record)
    }

    pub async fn rename_chat(
        &self,
        chat_id: &ChatId,
        custom_title: Option<&str>,
    ) -> Result<Option<ChatRecord>, ChatError> {
        let chat_id_write = chat_id.clone();
        let custom_owned = custom_title.map(str::to_string);
        let updated = self
            .db
            .write(move |db| rename_chat_in_db(db, &chat_id_write, custom_owned.as_deref()))
            .await?;

        if let Some(ref record) = updated
            && let Some(active) = self.get_active_chat(chat_id)
        {
            active.apply_custom_title(record.custom_title.as_deref());
        }

        if updated.is_some() {
            self.host_events.emit(HostEvent::ChatSummaryChanged {
                chat_id: chat_id.clone(),
            });
        }

        Ok(updated)
    }

    /// Synchronously applies a custom title to any live `ActiveChat`, enqueues the SQLite update,
    /// and emits `HostEvent::ChatSummaryChanged` only after SQLite commits.
    pub fn rename_chat_detached(
        &self,
        chat_id: &ChatId,
        custom_title: Option<&str>,
    ) -> (Option<String>, u64) {
        let now = now_ms();
        let live_effective_title = self
            .get_active_chat(chat_id)
            .map(|active| active.apply_custom_title(custom_title));

        let chat_id_write = chat_id.clone();
        let custom_for_write = custom_title.map(str::to_owned);
        let host_events = self.host_events.clone();

        self.db.write_detached(move |db| {
            if rename_chat_in_db(db, &chat_id_write, custom_for_write.as_deref())?.is_some() {
                host_events.emit(HostEvent::ChatSummaryChanged {
                    chat_id: chat_id_write,
                });
            }

            Ok(())
        });

        (live_effective_title, now)
    }

    /// Returns `true` when `chat_id` has no persisted transcript items and no persisted side chats.
    pub async fn is_chat_empty_in_db(&self, chat_id: &ChatId) -> Result<bool, ChatError> {
        let _ = self.db.flush().await;
        let chat_id = chat_id.clone();
        Ok(self
            .db
            .read(move |db| is_chat_empty_in_db_read(db, &chat_id))
            .await?)
    }

    /// Reopens `chat_id` in SQLite, optionally checks whether `check_empty_chat_id` is empty in
    /// the same flushed pass, and emits `HostEvent::ChatSummaryChanged` after commit.
    pub async fn reopen_chat_tab_with_empty_check(
        &self,
        chat_id: &ChatId,
        check_empty_chat_id: Option<&ChatId>,
    ) -> Result<(Option<ChatRecord>, bool), ChatError> {
        let _ = self.db.flush().await;

        let chat_id_write = chat_id.clone();
        let empty_check_id = check_empty_chat_id.cloned();

        let patch = ChatRecordPatch {
            lifecycle: Some(ChatLifecycle::Open),
            hibernated: Some(false),
            archived_at_ms: FieldPatch::Clear,
            updated_at_ms: Some(now_ms()),
            ..ChatRecordPatch::default()
        };

        let (updated, source_empty) = self
            .db
            .write(move |db| {
                let source_empty = match empty_check_id.as_ref() {
                    Some(src) => is_chat_empty_in_db_read(db.read(), src)?,
                    None => false,
                };

                let updated = db.update_chat(&chat_id_write, &patch)?;
                Ok((updated, source_empty))
            })
            .await?;

        if updated.is_some() {
            self.host_events.emit(HostEvent::ChatSummaryChanged {
                chat_id: chat_id.clone(),
            });
        }

        Ok((updated, source_empty))
    }

    pub async fn set_chat_lifecycle(
        &self,
        chat_id: &ChatId,
        lifecycle: ChatLifecycle,
    ) -> Result<Option<ChatRecord>, ChatError> {
        let chat_id_write = chat_id.clone();
        let now = now_ms();

        let updated = self
            .db
            .write(move |db| {
                let patch = ChatRecordPatch {
                    lifecycle: Some(lifecycle),
                    updated_at_ms: Some(now),
                    ..ChatRecordPatch::default()
                };
                db.update_chat(&chat_id_write, &patch)
            })
            .await?;

        if updated.is_some() {
            self.host_events.emit(HostEvent::ChatSummaryChanged {
                chat_id: chat_id.clone(),
            });
        }

        Ok(updated)
    }

    pub async fn load_history_tail(
        &self,
        chat_id: &ChatId,
        page_size: usize,
    ) -> Result<TranscriptPage, ChatError> {
        let chat_id = chat_id.clone();

        Ok(self
            .db
            .read(move |db| {
                let mut page = db.get_transcript_tail(&chat_id, page_size)?;
                ensure_items_diffs_precomputed(&mut page.items);
                Ok(page)
            })
            .await?)
    }

    pub async fn load_history_page_before(
        &self,
        chat_id: &ChatId,
        before_seq: i64,
        page_size: usize,
    ) -> Result<TranscriptPage, ChatError> {
        let chat_id = chat_id.clone();

        Ok(self
            .db
            .read(move |db| {
                let mut page = db.get_transcript_page_before(&chat_id, before_seq, page_size)?;
                ensure_items_diffs_precomputed(&mut page.items);
                Ok(page)
            })
            .await?)
    }

    pub async fn open_subagent(
        &self,
        chat_id: &ChatId,
        subagent_id: SubagentId,
        page_size: Option<usize>,
    ) -> Option<(SubagentViewSnapshot, SubagentStreamHandle)> {
        if let Some(active) = self.get_active_chat(chat_id)
            && let Some((snapshot, handle, needs_history_load)) =
                active.open_subagent(&subagent_id, page_size).await
        {
            if needs_history_load && let Some(runtime_handle) = self.resolve_tokio_handle() {
                let target_active = Arc::clone(&active);
                let target_id = subagent_id;

                runtime_handle.spawn(async move {
                    let _ = target_active
                        .load_subagent_history_if_needed(target_id)
                        .await;
                });
            }

            return Some((snapshot, handle));
        }

        let chat_id_read = chat_id.clone();
        let sub_id_read = subagent_id.clone();
        let limit = page_size.unwrap_or(DEFAULT_PAGE_SIZE);

        let snapshot = self
            .db
            .read(move |db| {
                let mut snapshot =
                    load_dormant_subagent_snapshot(&chat_id_read, &sub_id_read, limit, db);
                if let Some(ref mut view) = snapshot {
                    ensure_items_diffs_precomputed(&mut view.view.items);
                }
                Ok(snapshot)
            })
            .await
            .ok()
            .flatten()?;

        Some((snapshot, SubagentStreamHandle::read_only(subagent_id)))
    }

    pub async fn load_subagent_page(
        &self,
        chat_id: &ChatId,
        subagent_id: &SubagentId,
        before_index: usize,
        page_size: usize,
    ) -> Option<ChatSnapshot> {
        if let Some(active) = self.get_active_chat(chat_id) {
            return active
                .load_subagent_page(subagent_id, before_index, page_size)
                .await;
        }

        let chat_id_read = chat_id.clone();
        let sub_id_read = subagent_id.clone();

        self.db
            .read(move |db| {
                let Some(summary) = db.list_chat_subagents(&chat_id_read).ok().and_then(|subs| {
                    subs.into_iter()
                        .find(|rec| rec.summary.subagent_id == sub_id_read)
                        .map(|rec| rec.summary)
                }) else {
                    return Ok(None);
                };

                let mut page = load_dormant_subagent_page(
                    &chat_id_read,
                    &sub_id_read,
                    &summary,
                    before_index,
                    page_size,
                    db,
                );

                if let Some(ref mut snapshot) = page {
                    ensure_items_diffs_precomputed(&mut snapshot.items);
                }

                Ok(page)
            })
            .await
            .ok()
            .flatten()
    }

    pub async fn stop_subagent(
        &self,
        chat_id: &ChatId,
        subagent_id: SubagentId,
    ) -> Result<SubagentStopOutcome, ChatError> {
        let Some(active) = self.get_active_chat(chat_id) else {
            return Ok(SubagentStopOutcome::NotRunning);
        };
        active.stop_subagent(subagent_id).await
    }

    pub async fn stop_background_task(
        &self,
        chat_id: &ChatId,
        task_id: BackgroundTaskId,
    ) -> Result<SubagentStopOutcome, ChatError> {
        let Some(active) = self.get_active_chat(chat_id) else {
            return Ok(SubagentStopOutcome::NotRunning);
        };
        active.stop_background_task(task_id).await
    }

    pub async fn outline(&self, chat_id: &ChatId) -> Result<ConversationOutline, ChatError> {
        if let Some(active) = self.get_active_chat(chat_id) {
            return Ok(active.outline());
        }

        let chat_id_read = chat_id.clone();
        self.db
            .read(move |db| db.get_conversation_outline(&chat_id_read))
            .await?
            .ok_or_else(|| ChatError::not_found(format!("Chat {} not found", chat_id.as_str())))
    }

    pub fn recent_user_prompts_if_active(
        &self,
        chat_id: &ChatId,
        limit: usize,
    ) -> Option<Vec<String>> {
        self.get_active_chat(chat_id)
            .map(|active| active.recent_user_prompts(limit))
    }

    pub fn set_artifact_status(
        &self,
        chat_id: &ChatId,
        artifact_id: &str,
        status: ArtifactStatus,
    ) -> Result<bool, ChatError> {
        let active = self.require_active_chat(chat_id)?;
        Ok(active.set_artifact_status(artifact_id, status))
    }

    pub fn submit_prompt(
        &self,
        chat_id: &ChatId,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
    ) -> Result<(), ChatError> {
        let active = self.require_active_chat(chat_id)?;
        active.submit_prompt(text, attachments, references)
    }

    pub async fn cancel_turn(&self, chat_id: &ChatId) -> Result<(), ChatError> {
        let active = self.require_active_chat(chat_id)?;
        active.cancel_turn().await
    }

    pub async fn rewind_chat(
        &self,
        request: RewindChatRequest,
    ) -> Result<RewindChatOutcome, ChatError> {
        let active = match self.get_active_chat(&request.chat_id) {
            Some(existing) if existing.is_live() => existing,
            _ => {
                self.resume_chat(ResumeChatRequest {
                    chat_id: request.chat_id.clone(),
                    provider: request.provider.clone(),
                    mcp_servers: request.mcp_servers.clone(),
                    allow_html_file_read: request.allow_html_file_read,
                    bot_context: None,
                })
                .await?
            }
        };

        let active_cwd = active.cwd();
        let active_workspace_id = active.workspace_id();
        let (additional_dirs, workspace_bot_id) = self
            .resolve_workspace_session_context(&active_workspace_id, &active_cwd)
            .await?;

        let bot_context = active.bot_session().map(BotMcpContext::from).or_else(|| {
            workspace_bot_id.map(|bot_id| BotMcpContext {
                bot_id,
                mode: BotSessionMode::Normal,
            })
        });

        let merged_mcp = self
            .prepare_chat_mcp_servers(
                &request.provider,
                &request.chat_id,
                &active_cwd,
                &additional_dirs,
                request.allow_html_file_read,
                bot_context,
                request.mcp_servers,
            )
            .await?;

        active
            .rewind_to_turn(
                request.target_turn,
                request.scope,
                additional_dirs,
                merged_mcp,
            )
            .await
    }

    pub fn respond_permission(
        &self,
        chat_id: &ChatId,
        permission_request_id: &str,
        decision: PermissionDecision,
    ) -> Result<(), ChatError> {
        let granted_always = matches!(
            &decision,
            PermissionDecision::Selected { option_id } if option_id == MCP_ALLOW_ALWAYS_OPTION_ID
        );
        let active = self.require_active_chat(chat_id)?;
        active.respond_permission(permission_request_id, decision)?;

        if granted_always {
            let others: Vec<Arc<ActiveChat>> = self
                .active_chats
                .lock()
                .iter()
                .filter(|(id, _)| *id != chat_id)
                .map(|(_, chat)| Arc::clone(chat))
                .collect();

            for chat in others {
                chat.auto_approve_allowed_mcp_permissions();
            }
        }

        Ok(())
    }

    pub async fn respond_question(
        &self,
        chat_id: &ChatId,
        question_request_id: &str,
        decision: QuestionDecision,
    ) -> Result<(), ChatError> {
        self.respond_question_with_resume(
            chat_id,
            question_request_id,
            decision,
            |workspace_id, provider| async move {
                let mcp_servers = self.effective_mcp_servers(&workspace_id).await?;

                self.resume_chat(ResumeChatRequest {
                    chat_id: chat_id.clone(),
                    provider,
                    mcp_servers,
                    allow_html_file_read: false,
                    bot_context: None,
                })
                .await?;

                Ok(())
            },
        )
        .await
    }

    /// Only start a dormant session for a validated async reply. Desktop callers can use
    /// their usual startup path to apply queued model and permission changes first.
    pub async fn respond_question_with_resume<F>(
        &self,
        chat_id: &ChatId,
        question_request_id: &str,
        decision: QuestionDecision,
        resume: impl FnOnce(WorkspaceId, ProviderConfig) -> F,
    ) -> Result<(), ChatError>
    where
        F: Future<Output = Result<(), ChatError>>,
    {
        let active = self.require_active_chat(chat_id)?;

        active
            .respond_question_with_resume(question_request_id, decision, async {
                let provider_id = active.provider_id();

                let provider = self
                    .db
                    .read(move |db| db.get_provider(&provider_id))
                    .await?
                    .filter(|provider| provider.enabled)
                    .ok_or_else(|| ChatError::not_ready("Chat provider is missing or disabled"))?;

                resume(active.workspace_id(), provider).await
            })
            .await
    }

    pub fn reopen_async_question(
        &self,
        chat_id: &ChatId,
        message_id: &str,
    ) -> Result<(), ChatError> {
        let active = self.require_active_chat(chat_id)?;
        active.reopen_async_question(message_id)
    }

    pub fn respond_url(
        &self,
        chat_id: &ChatId,
        elicitation_request_id: &str,
        decision: UrlDecision,
    ) -> Result<(), ChatError> {
        let active = self.require_active_chat(chat_id)?;
        active.respond_url(elicitation_request_id, decision)
    }

    pub async fn set_mode(&self, chat_id: &ChatId, mode_id: String) -> Result<(), ChatError> {
        let active = self.require_active_chat(chat_id)?;
        active.set_mode(mode_id).await
    }

    pub fn update_dormant_chat_provider(
        &self,
        chat_id: &ChatId,
        provider_id: ProviderId,
        provider_kind: ProviderType,
    ) {
        if let Some(chat) = self.get_active_chat(chat_id)
            && !chat.is_live()
        {
            chat.sync_provider(
                provider_id,
                provider_kind,
                Some(Arc::clone(&self.thought_level_memory)),
            );
        }
    }

    pub async fn set_config_option(
        &self,
        chat_id: &ChatId,
        config_id: String,
        value: String,
    ) -> Result<(), ChatError> {
        let active = self.require_active_chat(chat_id)?;
        active.set_config_option(config_id, value).await
    }

    pub async fn steer_prompt(
        &self,
        chat_id: &ChatId,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
    ) -> Result<(), ChatError> {
        let active = self.require_active_chat(chat_id)?;
        active.steer_prompt(text, attachments, references).await
    }

    pub async fn steer_queued_prompt(
        &self,
        chat_id: &ChatId,
        item_id: &str,
    ) -> Result<(), ChatError> {
        let active = self.require_active_chat(chat_id)?;
        active.steer_queued_prompt(item_id).await
    }

    pub fn remove_queued_prompt(&self, chat_id: &ChatId, item_id: &str) -> Result<bool, ChatError> {
        let active = self.require_active_chat(chat_id)?;
        Ok(active.remove_queued_prompt(item_id))
    }

    pub fn update_queued_prompt(
        &self,
        chat_id: &ChatId,
        item_id: &str,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
    ) -> Result<bool, ChatError> {
        let active = self.require_active_chat(chat_id)?;
        active.update_queued_prompt(item_id, text, attachments, references)
    }

    pub fn move_queued_prompt(
        &self,
        chat_id: &ChatId,
        item_id: &str,
        delta: isize,
    ) -> Result<bool, ChatError> {
        let active = self.require_active_chat(chat_id)?;
        Ok(active.move_queued_prompt(item_id, delta))
    }

    pub fn set_queued_prompt_editing(
        &self,
        chat_id: &ChatId,
        item_id: &str,
        editing: bool,
    ) -> Result<bool, ChatError> {
        let active = self.require_active_chat(chat_id)?;
        active.set_queued_prompt_editing(item_id, editing)
    }

    pub fn clear_queued_prompt_editing(&self, chat_id: &ChatId) -> Result<bool, ChatError> {
        let Some(active) = self.get_active_chat(chat_id) else {
            return Ok(false);
        };
        active.clear_queued_prompt_editing()
    }

    pub fn pause_queue(&self, chat_id: &ChatId) -> Result<(), ChatError> {
        let active = self.require_active_chat(chat_id)?;
        active.pause_queue();
        Ok(())
    }

    pub fn resume_queue(&self, chat_id: &ChatId) -> Result<(), ChatError> {
        let active = self.require_active_chat(chat_id)?;
        active.resume_queue()
    }

    pub fn clear_queue(&self, chat_id: &ChatId) -> Result<(), ChatError> {
        let active = self.require_active_chat(chat_id)?;
        active.clear_queue();
        Ok(())
    }

    pub async fn shutdown(&self) {
        self.quota_service.shutdown();
        self.token_usage_service.shutdown();
        let chats: Vec<Arc<ActiveChat>> =
            self.active_chats.lock().drain().map(|(_, v)| v).collect();

        for chat in chats {
            chat.close().await;
        }

        self.client_factory.shutdown().await;
        self.shared_mcp_service.shutdown().await;

        if let Some(mcp_server) = self.mcp_server.get() {
            mcp_server.shutdown().await;
        }
    }

    fn require_active_chat(&self, chat_id: &ChatId) -> Result<Arc<ActiveChat>, ChatError> {
        self.get_active_chat(chat_id)
            .ok_or_else(|| ChatError::not_found(format!("Chat {} is not active", chat_id.as_str())))
    }

    fn publisher_config(&self) -> ViewPublisherConfig {
        ViewPublisherConfig {
            coalesce_ms: self.coalesce_ms.load(Ordering::Relaxed),
            ..ViewPublisherConfig::default()
        }
    }
}

fn is_chat_empty_in_db_read(db: DbRead<'_>, chat_id: &ChatId) -> Result<bool, StorageError> {
    let has_items = db
        .get_transcript_tail(chat_id, 1)
        .map(|tail| tail.total_items > 0)
        .unwrap_or(false);

    if has_items {
        return Ok(false);
    }

    let side_chats = db.list_chats(&ChatListFilter {
        workspace_id: None,
        include_archived: true,
        chat_type: Some(ChatType::Side),
        parent_chat_id: Some(chat_id.clone()),
        ..ChatListFilter::default()
    })?;

    Ok(side_chats.is_empty())
}

struct RuntimeTokenUsageBackend;

impl TokenUsageProbeBackend for RuntimeTokenUsageBackend {
    fn resolve_context(&self) -> BoxFuture<'_, Result<ResolvedTokenUsageContext, ChatError>> {
        Box::pin(async move {
            let env = LoginShellEnv::resolve_async().await;
            let cwd = resolve_home_dir()
                .or_else(|| env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("."));
            let timezone = resolve_local_timezone();
            Ok(ResolvedTokenUsageContext { env, cwd, timezone })
        })
    }
}

struct RuntimeQuotaBackend {
    runtime: Weak<ChatRuntime>,
}

impl QuotaProbeBackend for RuntimeQuotaBackend {
    fn list_providers(&self) -> BoxFuture<'_, Result<Vec<ProviderConfig>, ChatError>> {
        Box::pin(async move {
            let Some(rt) = self.runtime.upgrade() else {
                return Ok(Vec::new());
            };
            rt.list_providers().await
        })
    }

    fn resolve_probe_env(
        &self,
        provider: ProviderConfig,
    ) -> BoxFuture<'_, Result<ResolvedQuotaProbeEnv, ChatError>> {
        Box::pin(async move {
            let Some(rt) = self.runtime.upgrade() else {
                return Err(ChatError::not_ready("Chat runtime has been shut down"));
            };

            let (env_overrides, unset_env) = rt.resolve_provider_env(&provider).await?;
            let mut env = LoginShellEnv::resolve_async().await;
            apply_driver_dir_env(&mut env, &provider.options);

            apply_resolved_env(
                &mut env,
                &EffectiveProviderEnv {
                    overrides: env_overrides.clone(),
                    unset_env: unset_env.clone(),
                },
            );

            let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let debug_log_path =
                resolve_provider_debug_log_path(rt.debug_log_dir.as_deref(), &provider, now_ms());

            Ok(ResolvedQuotaProbeEnv {
                env,
                env_overrides,
                unset_env,
                cwd,
                debug_log_path,
            })
        })
    }

    fn read_active_claude_usage(
        &self,
        provider_id: ProviderId,
        timeout_duration: Duration,
    ) -> BoxFuture<'_, Result<Option<ClaudeUsageProbeData>, ChatError>> {
        Box::pin(async move {
            let Some(rt) = self.runtime.upgrade() else {
                return Ok(None);
            };

            let client = {
                let chats = rt.active_chats.lock();
                chats
                    .values()
                    .find_map(|active| active.live_client_if_provider(&provider_id))
            };

            let Some(client) = client else {
                return Ok(None);
            };

            match timeout(timeout_duration, client.read_claude_usage()).await {
                Ok(result) => result,
                Err(_) => Err(ChatError::internal(
                    "Timed out while reading Claude Code usage",
                )),
            }
        })
    }

    fn probe_codex_rate_limits(
        &self,
        provider: ProviderConfig,
        env: ResolvedQuotaProbeEnv,
        timeout_duration: Duration,
    ) -> BoxFuture<'_, Result<CodexRateLimitsPair, ChatError>> {
        Box::pin(async move {
            let Some(rt) = self.runtime.upgrade() else {
                return Err(ChatError::not_ready("Chat runtime has been shut down"));
            };

            let request = ClientSpawnRequest {
                provider,
                cwd: env.cwd,
                additional_dirs: Vec::new(),
                env_overrides: env.env_overrides,
                unset_env: env.unset_env,
                mcp_servers: Vec::new(),
                mcp_bridge_binary: None,
                debug_log_path: env.debug_log_path,
                discovered_models: Vec::new(),
                telemetry: None,
            };

            rt.client_factory
                .probe_codex_rate_limits(request, timeout_duration)
                .await
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use nmd_storage::provider::{AcpProviderOptions, ProviderOptions};

    use super::*;
    use crate::client_factory::{build_acp_launch_config, resolve_provider_debug_log_path};

    #[test]
    fn acp_launch_config_forwards_unset_env_and_debug_log_file() {
        let mut antigravity = default_builtin_providers()
            .into_iter()
            .find(|p| matches!(p.options, ProviderOptions::Antigravity(_)))
            .expect("antigravity builtin");

        if let ProviderOptions::Antigravity(ref mut opts) = antigravity.options {
            opts.debug_log = true;
        }

        let log_dir = PathBuf::from("/tmp/nmd-logs");
        let log_path = resolve_provider_debug_log_path(Some(&log_dir), &antigravity, 12345)
            .expect("debug log path");
        assert_eq!(log_path, log_dir.join("antigravity-12345.log"));

        let launch = build_acp_launch_config(
            &ClientSpawnRequest {
                provider: antigravity,
                cwd: PathBuf::from("/tmp/repo"),
                additional_dirs: vec![
                    "/tmp/shared-lib".to_string(),
                    "  ".to_string(),
                    "/tmp/repo".to_string(),
                    "/tmp/shared-lib".to_string(),
                    "/tmp/docs".to_string(),
                ],
                env_overrides: BTreeMap::new(),
                unset_env: vec!["HTTP_PROXY".to_string(), "NODE_OPTIONS".to_string()],
                mcp_servers: Vec::new(),
                mcp_bridge_binary: None,
                debug_log_path: Some(log_path.clone()),
                discovered_models: Vec::new(),
                telemetry: None,
            },
            ClientIdentity::default(),
        )
        .expect("build antigravity launch config");

        assert_eq!(launch.unset_env, vec!["HTTP_PROXY", "NODE_OPTIONS"]);
        assert_eq!(launch.debug_log_path, Some(log_path.clone()));
        assert!(
            launch
                .args
                .windows(2)
                .any(|w| w[0] == "--log-file" && w[1] == log_path.to_string_lossy())
        );

        let add_dir_values: Vec<&str> = launch
            .args
            .windows(2)
            .filter_map(|w| (w[0] == "--add-dir").then_some(w[1].as_str()))
            .collect();
        assert_eq!(add_dir_values, vec!["/tmp/shared-lib", "/tmp/docs"]);

        let generic_acp = ProviderConfig {
            id: ProviderId::from("custom-acp"),
            name: "Custom ACP".to_string(),
            icon: "acp".to_string(),
            accent_color: None,
            enabled: true,
            is_builtin: false,
            options: ProviderOptions::Acp(AcpProviderOptions {
                preset: None,
                command: "my-acp".to_string(),
                args: vec!["--stdio".to_string()],
                debug_log: false,
                custom_api: None,
            }),
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: 9,
        };

        assert_eq!(
            resolve_provider_debug_log_path(Some(&log_dir), &generic_acp, 999),
            None
        );

        let generic_launch = build_acp_launch_config(
            &ClientSpawnRequest {
                provider: generic_acp,
                cwd: PathBuf::from("/tmp/repo"),
                additional_dirs: vec!["/tmp/shared-lib".to_string()],
                env_overrides: BTreeMap::new(),
                unset_env: vec!["SECRET_KEY".to_string()],
                mcp_servers: Vec::new(),
                mcp_bridge_binary: None,
                debug_log_path: None,
                discovered_models: Vec::new(),
                telemetry: None,
            },
            ClientIdentity::default(),
        )
        .expect("build generic acp launch config");

        assert_eq!(generic_launch.unset_env, vec!["SECRET_KEY"]);
        assert_eq!(generic_launch.debug_log_path, None);
        assert!(!generic_launch.args.iter().any(|arg| arg == "--add-dir"));
    }

    #[tokio::test]
    async fn attach_chat_preserves_live_chat_and_lifecycle_state_prunes_cleanly() {
        use nmd_protocol::workspace::WorkspaceType;
        use nmd_storage::records::WorkspaceConfig;
        use tempfile::TempDir;

        let dir = TempDir::new().expect("temp dir");

        let db = Database::open_in_memory().expect("in-memory sqlite");

        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
        let html_renders =
            Arc::new(HtmlRenderStore::open(dir.path().join("html")).expect("html renders"));

        let ws = WorkspaceConfig {
            id: WorkspaceId::from("ws-lifecycle"),
            name: "Lifecycle WS".to_string(),
            root_path: dir.path().to_string_lossy().to_string(),
            additional_dirs: Vec::new(),
            trust_policy: Default::default(),
            default_provider_id: None,
            workspace_type: WorkspaceType::Standard,
            bot_id: None,
            temporary: false,
            pinned: false,
            created_at_ms: 1,
            updated_at_ms: 1,
        };
        let ws_seed = ws.clone();
        db.write(move |db| db.upsert_workspace(&ws_seed, None))
            .await
            .expect("insert ws");

        let runtime = ChatRuntime::start(ChatRuntimeConfig::new(db, blobs, html_renders))
            .await
            .expect("start runtime");

        let claude_provider = runtime
            .ensure_default_providers()
            .await
            .expect("seed default providers")
            .into_iter()
            .find(|p| p.ty() == ProviderType::Claude)
            .expect("claude builtin");

        let record = runtime
            .create_local_chat(
                &ws.id,
                &claude_provider,
                ws.root_path.clone(),
                Some("Lifecycle Test".to_string()),
            )
            .await
            .expect("create local chat");
        let chat_id = record.chat_id.clone();

        // 1. attach_chat inserts dormant once; second attach returns the same ActiveChat instance.
        let _ = runtime
            .attach_chat(&chat_id, Some(20))
            .await
            .expect("first attach");
        let first_active = runtime.get_active_chat(&chat_id).expect("registered");
        let _ = runtime
            .attach_chat(&chat_id, Some(20))
            .await
            .expect("second attach");
        let second_active = runtime.get_active_chat(&chat_id).expect("still registered");
        assert!(Arc::ptr_eq(&first_active, &second_active));

        // 2. begin_hibernate_chat -> finish_hibernate_chat prunes lifecycle map cleanly.
        let epoch1 = runtime.begin_hibernate_chat(&chat_id);
        assert_eq!(runtime.chat_lifecycle_states.lock().len(), 1);
        runtime.finish_hibernate_chat(&chat_id, epoch1).await;
        assert!(
            runtime.chat_lifecycle_states.lock().is_empty(),
            "finish_hibernate_chat must prune unused lifecycle state"
        );

        // 3. Monotonic epochs never collide even after pruning: stale epoch1 is ignored after new hibernate.
        let epoch2 = runtime.begin_hibernate_chat(&chat_id);
        assert!(epoch2 > epoch1);
        runtime.finish_hibernate_chat(&chat_id, epoch1).await;

        // Pending epoch2 must STILL be preserved so real finish_hibernate_chat(epoch2) runs.
        assert_eq!(
            runtime
                .chat_lifecycle_states
                .lock()
                .get(&chat_id)
                .and_then(|s| s.pending_hibernate_epoch),
            Some(epoch2)
        );

        runtime.finish_hibernate_chat(&chat_id, epoch2).await;
        assert!(runtime.chat_lifecycle_states.lock().is_empty());
        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn prepare_chat_mcp_servers_skips_failed_shared_mcp_and_records_failure() {
        use nmd_storage::mcp::{McpServerScope, McpTransportConfig};
        use tempfile::TempDir;

        use crate::mcp::{HTML_RENDER_MCP_SERVER_NAME, SharedMcpState};

        let dir = TempDir::new().expect("temp dir");
        let db = Database::open_in_memory().expect("in-memory sqlite");
        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
        let html_renders =
            Arc::new(HtmlRenderStore::open(dir.path().join("html")).expect("html renders"));
        let runtime = ChatRuntime::start(ChatRuntimeConfig::new(db, blobs, html_renders))
            .await
            .expect("start runtime");
        let provider = default_builtin_providers()
            .into_iter()
            .next()
            .expect("builtin provider");

        let broken_shared = McpServerConfig {
            id: McpServerId::from("broken-shared"),
            name: "broken_mcp".to_string(),
            scope: McpServerScope::Global,
            workspace_id: None,
            enabled: true,
            updated_at_ms: 1,
            transport: McpTransportConfig::Stdio {
                command: "nonexistent-shared-mcp-binary-99999".to_string(),
                args: Vec::new(),
                env: Vec::new(),
                share_via_http: true,
            },
        };

        let healthy_plain = McpServerConfig {
            id: McpServerId::from("plain-stdio"),
            name: "plain_mcp".to_string(),
            scope: McpServerScope::Global,
            workspace_id: None,
            enabled: true,
            updated_at_ms: 2,
            transport: McpTransportConfig::Stdio {
                command: "node".to_string(),
                args: vec!["ok.js".to_string()],
                env: Vec::new(),
                share_via_http: false,
            },
        };

        let merged = runtime
            .prepare_chat_mcp_servers(
                &provider,
                &ChatId::from("chat-skip-failed"),
                dir.path().to_string_lossy().as_ref(),
                &[],
                false,
                None,
                vec![broken_shared, healthy_plain],
            )
            .await
            .expect("failed shared MCP must not block session preparation");

        assert!(merged.iter().any(|s| s.name == HTML_RENDER_MCP_SERVER_NAME));
        assert!(merged.iter().any(|s| s.name == "plain_mcp"));
        assert!(!merged.iter().any(|s| s.name == "broken_mcp"));

        let status = runtime
            .shared_mcp_statuses()
            .iter()
            .find(|st| st.server_id.as_str() == "broken-shared")
            .cloned()
            .expect("failed status recorded");
        assert_eq!(status.state, SharedMcpState::Failed);
        assert!(status.detail.as_deref().is_some_and(|d| !d.is_empty()));
        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn runtime_hooks_connect_builtin_tool_provider_bot_home_and_attention() {
        use nmd_base::id::BotId;
        use nmd_protocol::workspace::WorkspaceType;
        use nmd_storage::mcp::McpTransportConfig;
        use rmcp::model::{CallToolResult, JsonObject, Tool};
        use serde_json::{Map, Value, json};
        use tempfile::TempDir;

        use crate::host_events::HostAttentionType;
        use crate::mcp::{BuiltinMcpGrant, HTML_RENDER_MCP_SERVER_NAME, post_mcp_loopback_request};

        struct PingProvider;

        impl BuiltinToolProvider for PingProvider {
            fn list_tools(&self, grant: &BuiltinMcpGrant) -> Vec<Tool> {
                if grant.bot_context.is_none() {
                    return Vec::new();
                }
                let mut schema = JsonObject::new();
                schema.insert("type".to_string(), json!("object"));
                vec![Tool::new("bot_ping", "Ping bot", Arc::new(schema))]
            }

            fn call_tool<'a>(
                &'a self,
                name: &'a str,
                _args: Map<String, Value>,
                grant: &'a BuiltinMcpGrant,
            ) -> BoxFuture<'a, Option<CallToolResult>> {
                Box::pin(async move {
                    if name != "bot_ping" {
                        return None;
                    }

                    let ctx = grant.bot_context.as_ref()?;

                    Some(CallToolResult::structured(json!({
                        "pong": ctx.bot_id.as_str(),
                        "mode": ctx.mode.as_str(),
                    })))
                })
            }
        }

        let dir = TempDir::new().expect("temp dir");
        let db = Database::open_in_memory().expect("in-memory sqlite");
        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
        let html_renders =
            Arc::new(HtmlRenderStore::open(dir.path().join("html")).expect("html renders"));
        let runtime = ChatRuntime::new(ChatRuntimeConfig::new(db, blobs, html_renders));

        // Registering a tool provider before `start_services()` must take effect once the server starts.
        runtime.register_builtin_tool_provider(Arc::new(PingProvider));
        runtime.start_services().await.expect("start services");
        let bot_id = BotId::from("bot-runtime-test");
        let ws_id = WorkspaceId::from("ws-bot-home");

        let ws = WorkspaceConfig {
            id: ws_id.clone(),
            name: "Bot Home".to_string(),
            root_path: dir.path().to_string_lossy().into_owned(),
            additional_dirs: Vec::new(),
            trust_policy: None,
            default_provider_id: None,
            workspace_type: WorkspaceType::BotHome,
            bot_id: Some(bot_id.clone()),
            temporary: false,
            pinned: false,
            created_at_ms: 1,
            updated_at_ms: 1,
        };

        runtime
            .upsert_workspace(&ws, None)
            .await
            .expect("save bot ws");
        let (_dirs, resolved_bot_id) = runtime
            .resolve_workspace_session_context(&ws_id, &ws.root_path)
            .await
            .expect("resolve context");
        assert_eq!(resolved_bot_id, Some(bot_id.clone()));

        let provider = default_builtin_providers()
            .into_iter()
            .next()
            .expect("builtin provider");

        let merged = runtime
            .prepare_chat_mcp_servers(
                &provider,
                &ChatId::from("chat-bot-1"),
                &ws.root_path,
                &[],
                false,
                Some(BotMcpContext {
                    bot_id: bot_id.clone(),
                    mode: BotSessionMode::Normal,
                }),
                Vec::new(),
            )
            .await
            .expect("prepare mcp servers");

        let builtin = merged
            .iter()
            .find(|s| s.name == HTML_RENDER_MCP_SERVER_NAME)
            .expect("builtin mcp config");

        let McpTransportConfig::Http { url, headers, .. } = &builtin.transport else {
            panic!("expected http builtin mcp transport");
        };

        let token = headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case("authorization"))
            .and_then(|h| h.value.strip_prefix("Bearer "))
            .expect("bearer header");

        let call_resp = post_mcp_loopback_request(
            url,
            token,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "bot_ping", "arguments": {} }
            }),
        )
        .await
        .expect("call bot_ping");

        assert_eq!(
            call_resp["result"]["structuredContent"]["pong"],
            json!("bot-runtime-test")
        );
        let mut events_rx = runtime.subscribe_host_events();

        runtime.emit_attention(HostAttentionEvent {
            chat_id: ChatId::from("chat-bot-1"),
            workspace_id: ws_id,
            chat_title: "Scout".to_string(),
            ty: HostAttentionType::QuestionAsked,
            title: "Scout · Needs you".to_string(),
            body: "Approve deploy?".to_string(),
            at_ms: 42,
        });

        let received = events_rx.try_recv().expect("attention event");

        match received {
            HostEvent::Attention(att) => {
                assert_eq!(att.ty, HostAttentionType::QuestionAsked);
                assert_eq!(att.body, "Approve deploy?");
            }
            other => panic!("unexpected host event: {other:?}"),
        }

        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn detached_mutations_commit_before_emitting_host_events() {
        use nmd_protocol::workspace::WorkspaceType;
        use nmd_storage::records::WorkspaceConfig;
        use tempfile::TempDir;

        let dir = TempDir::new().expect("temp dir");
        let db = Database::open_in_memory().expect("in-memory sqlite");
        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
        let html_renders =
            Arc::new(HtmlRenderStore::open(dir.path().join("html")).expect("html renders"));
        let runtime = ChatRuntime::start(ChatRuntimeConfig::new(db, blobs, html_renders))
            .await
            .expect("start runtime");

        let providers = runtime
            .ensure_default_providers()
            .await
            .expect("seed providers");
        let claude = providers
            .into_iter()
            .find(|p| p.ty() == ProviderType::Claude)
            .expect("claude builtin");

        let mut events_rx = runtime.subscribe_host_events();

        async fn recv_matching(
            rx: &mut broadcast::Receiver<HostEvent>,
            pred: impl Fn(&HostEvent) -> bool,
        ) -> HostEvent {
            loop {
                let ev = timeout(Duration::from_secs(5), rx.recv())
                    .await
                    .expect("timed out waiting for host event")
                    .expect("host event channel open");

                if pred(&ev) {
                    return ev;
                }
            }
        }

        let ws = WorkspaceConfig {
            id: WorkspaceId::from("ws-post-commit"),
            name: "Post Commit".to_string(),
            root_path: dir.path().to_string_lossy().to_string(),
            additional_dirs: Vec::new(),
            trust_policy: Default::default(),
            default_provider_id: None,
            workspace_type: WorkspaceType::Standard,
            bot_id: None,
            temporary: false,
            pinned: false,
            created_at_ms: 1,
            updated_at_ms: 1,
        };
        runtime.upsert_workspace_detached(ws.clone());

        let _ = recv_matching(&mut events_rx, |ev| {
            matches!(ev, HostEvent::WorkspacesChanged)
        })
        .await;
        let stored_ws = runtime.list_workspaces().await.expect("list workspaces");
        assert!(stored_ws.iter().any(|entry| entry.id == ws.id));

        let record = new_local_chat_record(&ws.id, &claude, ws.root_path.clone(), Some("Initial"));
        let chat_id = record.chat_id.clone();
        runtime.persist_local_chat_detached(record);

        let _ = recv_matching(
            &mut events_rx,
            |ev| matches!(ev, HostEvent::ChatSummaryChanged { chat_id: id } if id == &chat_id),
        )
        .await;

        let stored = runtime
            .get_chat(&chat_id)
            .await
            .expect("get chat")
            .expect("chat committed before event");
        assert_eq!(stored.title, "Initial");

        let _ = runtime.rename_chat_detached(&chat_id, Some("Renamed"));

        let _ = recv_matching(
            &mut events_rx,
            |ev| matches!(ev, HostEvent::ChatSummaryChanged { chat_id: id } if id == &chat_id),
        )
        .await;

        let renamed = runtime
            .get_chat(&chat_id)
            .await
            .expect("get renamed chat")
            .expect("renamed chat present");
        assert_eq!(renamed.custom_title.as_deref(), Some("Renamed"));

        let _ = runtime.begin_hibernate_chat(&chat_id);

        let _ = recv_matching(
            &mut events_rx,
            |ev| matches!(ev, HostEvent::ChatSummaryChanged { chat_id: id } if id == &chat_id),
        )
        .await;

        let hibernated = runtime
            .get_chat(&chat_id)
            .await
            .expect("get hibernated chat")
            .expect("hibernated chat present");
        assert!(hibernated.hibernated);

        runtime.delete_chat_detached(&chat_id);

        let _ = recv_matching(
            &mut events_rx,
            |ev| matches!(ev, HostEvent::ChatDeleted { chat_id: id } if id == &chat_id),
        )
        .await;

        assert!(
            runtime
                .get_chat(&chat_id)
                .await
                .expect("get deleted")
                .is_none()
        );

        runtime.shutdown().await;
    }
}
