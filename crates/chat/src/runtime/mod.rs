//! Top-level async runtime facade coordinating SQLite storage, active chat sessions,
//! providers, workspaces, MCP approvals, and host lifecycle events.

pub use self::providers::ensure_default_providers_in_db;
pub use crate::client_factory::{AgentClientFactory, ClientIdentity, ClientSpawnRequest};

mod external_sync;
mod fork;
mod providers;
mod sessions;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use gpui_tokio::spawn_blocking;
use nmd_agent_core::harness::HarnessRegistry;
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
    SubagentStopOutcome, SubagentStreamEvent, SubagentViewSnapshot, TranscriptItem, ViewSlots,
};
use nmd_protocol::provider::{DiscoveredProviderModel, ProviderType};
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
use nmd_storage::{Database, DbRead, DbWrite, StorageError, TranscriptStorageTarget};
use parking_lot::{Mutex, RwLock};
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{OnceCell, broadcast, mpsc, oneshot, watch};
use tracing::warn;
use uuid::Uuid;

use self::fork::rename_chat_in_db;
use self::sessions::ChatLifecycleState;
use crate::active_chat::{
    ActiveChat, MAX_HYDRATED_TRANSCRIPT_ITEMS, PromptInjector, RewindChatOutcome,
};
use crate::agent_client::{
    BoxFuture, ClientEvent, PermissionDecision, QuestionDecision, SharedAgentClient, UrlDecision,
    normalize_chat_title,
};
use crate::client_factory::{
    provider_auto_allow_mcp_in_auto_mode, resolve_provider_debug_log_path,
};
use crate::diff_builder::ensure_items_diffs_precomputed;
use crate::error::ChatError;
use crate::host_events::{HostAttentionEvent, HostEvent, HostEventBus};
use crate::mcp::builtin::SharedBuiltinToolProviders;
use crate::mcp::{
    BotMcpContext, BuiltinMcpServer, BuiltinToolProvider, SharedMcpActorRunner, SharedMcpService,
    SharedMcpStatus, discover_mcp_bridge_binary,
};
use crate::mcp_approvals::McpApprovalStore;
use crate::provider_ops::{EffectiveProviderEnv, apply_resolved_env};
use crate::quota::{
    ProviderQuotaService, QuotaActorRunner, QuotaProbeBackend, QuotaProbeEnv, QuotaServiceConfig,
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

/// Selects whether a persistence write waits for SQLite commit or enqueues fire-and-forget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitMode {
    Await,
    Detached,
}

/// Tab-level persistence action for a chat record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatTabOp {
    Close,
    Archive,
    Delete,
}

/// Handle for a SQLite write already enqueued in strict FIFO order on the writer thread.
pub struct WriteCommit<T> {
    rx: Option<oneshot::Receiver<Result<T, ChatError>>>,
}

impl<T> WriteCommit<T> {
    pub async fn wait(self) -> Result<T, ChatError> {
        match self.rx {
            Some(rx) => rx
                .await
                .map_err(|_| ChatError::Storage(StorageError::Closed))?,
            None => Err(ChatError::internal("cannot await a detached commit")),
        }
    }
}

pub struct ChatRuntimeConfig {
    pub db: Database,
    pub blobs: Arc<BlobStore>,
    pub html_renders: Arc<HtmlRenderStore>,
    pub harnesses: Arc<HarnessRegistry>,
    pub cipher: Arc<SecretCipher>,
    pub coalesce_ms: u64,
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
    pub fn new(
        db: Database,
        blobs: Arc<BlobStore>,
        html_renders: Arc<HtmlRenderStore>,
        harnesses: Arc<HarnessRegistry>,
    ) -> Self {
        Self {
            db,
            blobs,
            html_renders,
            harnesses,
            cipher: Arc::new(SecretCipher::ephemeral()),
            coalesce_ms: DEFAULT_COALESCE_MS,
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
    harnesses: Arc<HarnessRegistry>,
    cipher: Arc<SecretCipher>,
    mcp_server: OnceCell<Arc<BuiltinMcpServer>>,
    builtin_tool_providers: SharedBuiltinToolProviders,
    prompt_injector: RwLock<Option<Arc<dyn PromptInjector>>>,
    client_factory: Option<Arc<dyn AgentClientFactory>>,
    active_chats: Mutex<HashMap<ChatId, Arc<ActiveChat>>>,
    chat_lifecycle_states: Mutex<HashMap<ChatId, ChatLifecycleState>>,
    next_lifecycle_epoch: AtomicU64,
    model_discovery_epochs: Arc<providers::ModelDiscoveryEpochs>,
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

macro_rules! delegate_active_chat {
    (
        $(req_unit $u_fn:ident($($ua:ident: $ut:ty),*);)*
        $(req_ok_async $oa_fn:ident($($oaa:ident: $oat:ty),*) -> $oaret:ty;)*
        $(req_async $a_fn:ident($($aa:ident: $at:ty),*) -> $aret:ty;)*
    ) => {
        $(
            pub fn $u_fn(&self, chat_id: &ChatId $(, $ua: $ut)*) -> Result<(), ChatError> {
                self.require_active_chat(chat_id)?.$u_fn($($ua),*);
                Ok(())
            }
        )*
        $(
            pub async fn $oa_fn(&self, chat_id: &ChatId $(, $oaa: $oat)*) -> Result<$oaret, ChatError> {
                Ok(self.require_active_chat(chat_id)?.$oa_fn($($oaa),*).await)
            }
        )*
        $(
            pub async fn $a_fn(&self, chat_id: &ChatId $(, $aa: $at)*) -> Result<$aret, ChatError> {
                self.require_active_chat(chat_id)?.$a_fn($($aa),*).await
            }
        )*
    };
}

impl ChatRuntime {
    /// Synchronously constructs a `ChatRuntime` backed by the `Database` actor handle, stores,
    /// and workspace caches without performing any blocking database I/O.
    pub fn new(config: ChatRuntimeConfig) -> Arc<Self> {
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
            html_renders: config.html_renders,
            harnesses: config.harnesses,
            cipher: config.cipher,
            mcp_server: OnceCell::new(),
            builtin_tool_providers: Arc::new(RwLock::new(Vec::new())),
            prompt_injector: RwLock::new(None),
            client_factory: config.client_factory,
            active_chats: Mutex::new(HashMap::new()),
            chat_lifecycle_states: Mutex::new(HashMap::new()),
            next_lifecycle_epoch: AtomicU64::new(1),
            model_discovery_epochs: Arc::new(providers::ModelDiscoveryEpochs::default()),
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
                            warn!(%error, "failed to load persisted mcp_approvals; starting empty");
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
            self.for_each_active_chat(|active| {
                active.set_tokio_handle(Some(handle.clone()));
            });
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
                harnesses: Arc::clone(&self.harnesses),
            });
            let host_events = self.host_events.clone();
            tokio::spawn(runner.run(backend, host_events, QuotaServiceConfig::default()));
        }

        if let Some(runner) = self.token_usage_actor_runner.lock().take() {
            let backend: Arc<dyn TokenUsageProbeBackend> = Arc::new(RuntimeTokenUsageBackend {
                harnesses: Arc::clone(&self.harnesses),
            });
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

    pub fn register_builtin_tool_provider(&self, provider: Arc<dyn BuiltinToolProvider>) {
        self.builtin_tool_providers.write().push(provider);
    }

    pub fn set_prompt_injector(&self, injector: Option<Arc<dyn PromptInjector>>) {
        *self.prompt_injector.write() = injector.clone();
        self.for_each_active_chat(|chat| chat.set_prompt_injector(injector.clone()));
    }

    pub fn emit_attention(&self, event: HostAttentionEvent) {
        self.host_events.emit(HostEvent::Attention(Box::new(event)));
    }

    pub(super) fn emit_chat_summary_changed(&self, chat_id: &ChatId) {
        self.host_events.emit(HostEvent::ChatSummaryChanged {
            chat_id: chat_id.clone(),
        });
    }

    pub(super) fn chat_not_found(chat_id: &ChatId) -> ChatError {
        ChatError::not_found(format!("Chat {} not found", chat_id.as_str()))
    }

    pub(super) fn build_spawn_request(
        &self,
        provider: ProviderConfig,
        cwd: PathBuf,
        env_overrides: BTreeMap<String, String>,
        unset_env: Vec<String>,
    ) -> ClientSpawnRequest {
        let debug_log_path =
            resolve_provider_debug_log_path(self.debug_log_dir.as_deref(), &provider, now_ms());

        ClientSpawnRequest {
            provider,
            cwd,
            additional_dirs: Vec::new(),
            env_overrides,
            unset_env,
            mcp_servers: Vec::new(),
            mcp_bridge_binary: self.mcp_bridge_binary.get().and_then(Clone::clone),
            debug_log_path,
            discovered_models: Vec::new(),
            telemetry: None,
        }
    }

    pub(super) async fn spawn_client(
        &self,
        request: ClientSpawnRequest,
    ) -> Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), ChatError> {
        if let Some(factory) = &self.client_factory {
            return factory.spawn_client(request).await;
        }

        let ty = request.provider.ty();
        let harness = self.harnesses.get(ty).ok_or_else(|| {
            ChatError::unsupported(format!("Harness '{}' is not registered", ty.as_str()))
        })?;

        harness.runtime().spawn_client(request).await
    }

    pub(super) async fn discover_provider_models_via_runtime(
        &self,
        request: ClientSpawnRequest,
    ) -> Result<Vec<DiscoveredProviderModel>, ChatError> {
        if let Some(factory) = &self.client_factory {
            return factory.discover_provider_models(request).await;
        }

        let ty = request.provider.ty();
        let harness = self.harnesses.get(ty).ok_or_else(|| {
            ChatError::unsupported(format!("Harness '{}' is not registered", ty.as_str()))
        })?;

        harness.runtime().discover_models(request).await
    }

    /// Invalidates cached pooled backend processes for one provider or all providers when `None`.
    ///
    /// Quota cache invalidation is owned separately by [`ProviderQuotaService`].
    pub async fn invalidate_provider_pools(&self, provider_id: Option<&ProviderId>) {
        if TokioHandle::try_current().is_err()
            && let Some(handle) = self.resolve_tokio_handle()
        {
            let harnesses = Arc::clone(&self.harnesses);
            let factory = self.client_factory.clone();
            let pid = provider_id.cloned();

            let _ = handle
                .spawn(async move {
                    harnesses.invalidate_all_pools(pid.as_ref()).await;
                    if let Some(factory) = factory {
                        factory.invalidate_provider_pools(pid.as_ref()).await;
                    }
                })
                .await;
        } else {
            self.harnesses.invalidate_all_pools(provider_id).await;
            if let Some(factory) = &self.client_factory {
                factory.invalidate_provider_pools(provider_id).await;
            }
        }
    }

    fn for_each_active_chat(&self, mut f: impl FnMut(&Arc<ActiveChat>)) {
        let chats: Vec<Arc<ActiveChat>> = self.active_chats.lock().values().cloned().collect();
        for chat in &chats {
            f(chat);
        }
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

    pub fn stream_coalesce_ms(&self) -> u64 {
        self.coalesce_ms.load(Ordering::Relaxed)
    }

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
    pub fn set_external_sync_monitoring_enabled(&self, enabled: bool) {
        if self
            .external_sync_monitoring_enabled
            .swap(enabled, Ordering::Relaxed)
            == enabled
        {
            return;
        }

        let mut live_chats = Vec::new();

        self.for_each_active_chat(|active| {
            active.set_external_sync_monitoring_enabled(enabled);
            if enabled && active.is_live() {
                live_chats.push(Arc::clone(active));
            }
        });

        if !live_chats.is_empty()
            && let Some(rt_handle) = self.resolve_tokio_handle()
        {
            rt_handle.spawn(async move {
                for active in live_chats {
                    if active.is_live() {
                        active.record_local_external_write_and_followup(true).await;
                    }
                }
            });
        }
    }

    pub fn set_stream_coalesce_ms(&self, coalesce_ms: u64) {
        if self.coalesce_ms.swap(coalesce_ms, Ordering::Relaxed) == coalesce_ms {
            return;
        }
        self.for_each_active_chat(|chat| chat.set_coalesce_ms(coalesce_ms));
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

    pub fn harnesses(&self) -> &Arc<HarnessRegistry> {
        &self.harnesses
    }

    pub fn host_events(&self) -> &HostEventBus {
        &self.host_events
    }

    pub fn subscribe_host_events(&self) -> broadcast::Receiver<HostEvent> {
        self.host_events.subscribe()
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

    pub fn git_branch(&self) -> &GitBranchReader {
        &self.git_branch
    }

    pub fn get_provider_quotas(&self) -> Vec<ProviderQuotaSnapshot> {
        self.quota_service.get_quotas()
    }

    pub fn subscribe_provider_quotas(&self) -> watch::Receiver<Vec<ProviderQuotaSnapshot>> {
        self.quota_service.subscribe()
    }

    pub async fn refresh_provider_quota(
        &self,
        provider_id: Option<ProviderId>,
        force: bool,
    ) -> Result<Vec<ProviderQuotaSnapshot>, ChatError> {
        self.quota_service.refresh_quota(provider_id, force).await
    }

    pub fn get_token_usage(&self) -> TokenUsageSnapshot {
        self.token_usage_service.get_snapshot()
    }

    pub fn subscribe_token_usage(&self) -> watch::Receiver<TokenUsageSnapshot> {
        self.token_usage_service.subscribe()
    }

    pub async fn refresh_token_usage(
        &self,
        options: RefreshTokenUsageOptions,
    ) -> Result<TokenUsageSnapshot, ChatError> {
        self.token_usage_service.refresh(options).await
    }

    pub fn always_allowed_mcp_servers(&self) -> Arc<[McpServerApproval]> {
        Arc::clone(&*self.mcp_approvals_rx.borrow())
    }

    pub fn subscribe_mcp_approvals(&self) -> watch::Receiver<Arc<[McpServerApproval]>> {
        self.mcp_approvals_rx.clone()
    }

    pub fn shared_mcp_statuses(&self) -> Arc<[SharedMcpStatus]> {
        self.shared_mcp_service.statuses()
    }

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

    pub fn set_mcp_shared_idle_shutdown(&self, policy: McpSharedIdleShutdown) {
        self.shared_mcp_service.set_idle_shutdown(policy);
    }

    fn resolve_tokio_handle(&self) -> Option<TokioHandle> {
        TokioHandle::try_current()
            .ok()
            .or_else(|| self.tokio_handle.lock().clone())
    }

    fn register_active_chat(&self, chat_id: ChatId, active: Arc<ActiveChat>) {
        let handle = self.resolve_tokio_handle();
        active.set_tokio_handle(handle);
        self.active_chats.lock().insert(chat_id.clone(), active);
        self.emit_chat_summary_changed(&chat_id);
    }

    async fn update_mcp_approvals(
        &self,
        mutate: impl FnOnce(&mut McpApprovalStore) -> bool,
        on_chat: impl FnMut(&Arc<ActiveChat>),
    ) -> Result<bool, ChatError> {
        let (changed, persisted) = {
            let mut store = self.mcp_approvals.lock();
            let changed = mutate(&mut store);
            (changed, changed.then(|| store.to_persisted()))
        };

        if let Some(persisted) = persisted {
            let now = now_ms();
            self.db
                .write(move |db| db.set_mcp_approvals(&persisted, now))
                .await?;
        }

        self.for_each_active_chat(on_chat);

        Ok(changed)
    }

    pub async fn revoke_mcp_server_approval(&self, server_name: &str) -> Result<bool, ChatError> {
        self.update_mcp_approvals(
            |store| store.revoke_always_allow(server_name),
            |chat| chat.revoke_session_mcp_server(server_name),
        )
        .await
    }

    pub async fn clear_all_mcp_server_approvals(&self) -> Result<bool, ChatError> {
        self.update_mcp_approvals(McpApprovalStore::clear_all, |chat| {
            chat.clear_session_mcp_servers();
        })
        .await
    }

    pub(super) fn sync_provider_mcp_auto_allow(&self, provider: &ProviderConfig) {
        let enabled = provider_auto_allow_mcp_in_auto_mode(&self.harnesses, provider);
        self.for_each_active_chat(|chat| {
            if chat.provider_id() == provider.id {
                chat.set_auto_allow_mcp_in_auto_mode(enabled);
            }
        });
    }

    pub(super) fn invalidate_thought_level_memory_on_provider_update(
        &self,
        provider_id: &ProviderId,
        previous: Option<&ProviderModelSettings>,
        next: Option<&ProviderModelSettings>,
    ) {
        if did_provider_default_thought_level_change(previous, next) {
            self.thought_level_memory
                .lock()
                .clear_for_provider(provider_id);

            self.for_each_active_chat(|chat| {
                if &chat.provider_id() == provider_id {
                    chat.clear_all_session_sticky_thought_levels();
                }
            });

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

        self.for_each_active_chat(|chat| {
            if &chat.provider_id() == provider_id {
                for slug in &changed_slugs {
                    chat.clear_session_sticky_thought_level(slug);
                }
            }
        });
    }

    /// Enqueues a serialized SQLite write in strict FIFO order using `mode`.
    /// `on_commit` runs on SQLite's writer thread only after `write_op` succeeds so host events
    /// and cache refreshes always observe committed rows.
    pub(super) fn commit_write<T, F, C>(
        &self,
        mode: CommitMode,
        write_op: F,
        on_commit: C,
    ) -> WriteCommit<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut DbWrite<'_>) -> Result<T, ChatError> + Send + 'static,
        C: FnOnce(&DbWrite<'_>, &T, &HostEventBus) + Send + 'static,
    {
        let host_events = self.host_events.clone();

        match mode {
            CommitMode::Detached => {
                self.db.write_detached(move |db| match write_op(db) {
                    Ok(value) => {
                        on_commit(db, &value, &host_events);
                        Ok(())
                    }
                    Err(ChatError::Storage(err)) => Err(err),
                    Err(err) => {
                        warn!(%err, "detached runtime write rejected");
                        Ok(())
                    }
                });

                WriteCommit { rx: None }
            }
            CommitMode::Await => {
                let (tx, rx) = oneshot::channel();

                self.db.write_detached(move |db| {
                    let outcome = write_op(db);
                    if let Ok(ref value) = outcome {
                        on_commit(db, value, &host_events);
                    }
                    let _ = tx.send(outcome);
                    Ok(())
                });

                WriteCommit { rx: Some(rx) }
            }
        }
    }

    pub(super) fn commit_write_and_emit<T, F, E>(
        &self,
        mode: CommitMode,
        write_op: F,
        event: E,
    ) -> WriteCommit<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut DbWrite<'_>) -> Result<T, ChatError> + Send + 'static,
        E: FnOnce(&T) -> Option<HostEvent> + Send + 'static,
    {
        self.commit_write(mode, write_op, move |_db, value, events| {
            if let Some(ev) = event(value) {
                events.emit(ev);
            }
        })
    }

    pub async fn list_workspaces(&self) -> Result<Vec<WorkspaceConfig>, ChatError> {
        Ok(self.db.read(|db| db.list_workspaces()).await?)
    }

    pub fn commit_workspace_upsert(
        &self,
        workspace: WorkspaceConfig,
        sort_order: Option<i64>,
        mode: CommitMode,
    ) -> WriteCommit<()> {
        let workspace_id = workspace.id.clone();

        let commit = self.commit_write_and_emit(
            mode,
            move |db| Ok(db.upsert_workspace(&workspace, sort_order)?),
            |()| Some(HostEvent::WorkspacesChanged),
        );

        self.file_index.invalidate(Some(&workspace_id));

        commit
    }

    pub async fn upsert_workspace(
        &self,
        workspace: &WorkspaceConfig,
        sort_order: Option<i64>,
    ) -> Result<(), ChatError> {
        self.commit_workspace_upsert(workspace.clone(), sort_order, CommitMode::Await)
            .wait()
            .await
    }

    pub fn commit_workspace_delete(
        &self,
        workspace_id: &WorkspaceId,
        extra_chat_ids: Vec<ChatId>,
        mode: CommitMode,
    ) -> WriteCommit<Vec<ChatId>> {
        self.file_index.invalidate(Some(workspace_id));
        let ws_id = workspace_id.clone();

        self.commit_write(
            mode,
            move |db| Ok(db.delete_workspace(&ws_id)?),
            move |_db, deleted_chats, events| {
                events.emit(HostEvent::WorkspacesChanged);
                let mut emitted: HashSet<ChatId> = deleted_chats.iter().cloned().collect();
                emitted.extend(extra_chat_ids);
                for chat_id in emitted {
                    events.emit(HostEvent::ChatDeleted { chat_id });
                }
            },
        )
    }

    pub fn commit_workspace_remove_keep_data(
        &self,
        workspace_id: &WorkspaceId,
        removed_at_ms: u64,
        mode: CommitMode,
    ) -> WriteCommit<()> {
        self.file_index.invalidate(Some(workspace_id));
        let ws_id = workspace_id.clone();

        self.commit_write_and_emit(
            mode,
            move |db| {
                let _ = db.remove_workspace_keep_data(&ws_id, removed_at_ms)?;
                Ok(())
            },
            |()| Some(HostEvent::WorkspacesChanged),
        )
    }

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
            .commit_write_and_emit(
                CommitMode::Await,
                move |db| {
                    let _ = db.restore_workspace(&workspace)?;
                    Ok(hydrate(db.read(), &workspace.id, &cipher)?)
                },
                |_| Some(HostEvent::WorkspacesChanged),
            )
            .wait()
            .await?;

        self.file_index.invalidate(Some(&workspace_id));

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

    pub fn commit_mcp_server_upsert(
        &self,
        server: McpServerConfig,
        mode: CommitMode,
    ) -> WriteCommit<()> {
        self.shared_mcp_service.invalidate_server(&server.id);
        let cipher = Arc::clone(&self.cipher);

        self.commit_write(
            mode,
            move |db| Ok(db.upsert_mcp_server(&server, &cipher)?),
            |_, _, _| {},
        )
    }

    pub fn commit_mcp_server_delete(
        &self,
        server_id: &McpServerId,
        mode: CommitMode,
    ) -> WriteCommit<()> {
        self.shared_mcp_service.invalidate_server(server_id);
        let server_id = server_id.clone();

        self.commit_write(
            mode,
            move |db| {
                let _ = db.delete_mcp_server(&server_id)?;
                Ok(())
            },
            |_, _, _| {},
        )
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
                self.shared_mcp_service.invalidate_server(&srv.id);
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

    pub async fn chat_snapshot(
        &self,
        chat_id: &ChatId,
        page_size: Option<usize>,
    ) -> Option<ChatSnapshot> {
        let active = self.get_active_chat(chat_id)?;
        Some(active.snapshot(page_size).await)
    }

    /// Returns all transcript items from memory only when the active chat holds a complete
    /// prefix starting at sequence 0.
    pub async fn full_items_if_complete(&self, chat_id: &ChatId) -> Option<Vec<TranscriptItem>> {
        let active = self.get_active_chat(chat_id)?;
        active.full_items_if_complete().await
    }

    pub async fn chat_patches_since(
        &self,
        chat_id: &ChatId,
        from_revision: u64,
    ) -> Option<Vec<ChatPatch>> {
        let active = self.get_active_chat(chat_id)?;
        active.patches_since(from_revision).await
    }

    pub async fn attach_chat_since(
        &self,
        chat_id: &ChatId,
        from_revision: u64,
    ) -> Option<(Vec<ChatPatch>, u64, broadcast::Receiver<ChatPatch>)> {
        let active = self.get_active_chat(chat_id)?;
        active.attach_since(from_revision).await
    }

    pub fn subscribe_subagent_events(
        &self,
        chat_id: &ChatId,
    ) -> Option<broadcast::Receiver<SubagentStreamEvent>> {
        self.get_active_chat(chat_id)
            .map(|active| active.subscribe_subagent_events())
    }

    pub fn is_chat_locally_active(&self, chat_id: &ChatId, check_now_ms: u64) -> bool {
        self.get_active_chat(chat_id)
            .is_some_and(|active| active.is_likely_local_external_write(check_now_ms))
    }

    pub async fn recent_user_prompts_if_active(
        &self,
        chat_id: &ChatId,
        limit: usize,
    ) -> Option<Vec<String>> {
        let active = self.get_active_chat(chat_id)?;
        Some(active.recent_user_prompts(limit).await)
    }

    pub async fn set_draft(
        &self,
        chat_id: &ChatId,
        draft: &StoredComposerDraft,
    ) -> Result<(), ChatError> {
        let (chat_id, draft, now) = (chat_id.clone(), draft.clone(), now_ms());
        self.db
            .write(move |db| db.set_draft(&chat_id, &draft, now))
            .await?;
        Ok(())
    }

    pub async fn get_chat(&self, chat_id: &ChatId) -> Result<Option<ChatRecord>, ChatError> {
        let chat_id = chat_id.clone();
        Ok(self.db.read(move |db| db.get_chat(&chat_id)).await?)
    }

    pub async fn list_chats(&self, filter: &ChatListFilter) -> Result<Vec<ChatRecord>, ChatError> {
        let filter = filter.clone();
        Ok(self.db.read(move |db| db.list_chats(&filter)).await?)
    }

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

    pub fn commit_local_chat(&self, record: ChatRecord, mode: CommitMode) -> WriteCommit<()> {
        let chat_id = record.chat_id.clone();
        self.commit_write_and_emit(
            mode,
            move |db| Ok(db.upsert_chat(&record)?),
            move |()| Some(HostEvent::ChatSummaryChanged { chat_id }),
        )
    }

    pub async fn persist_local_chat(&self, record: &ChatRecord) -> Result<(), ChatError> {
        self.commit_local_chat(record.clone(), CommitMode::Await)
            .wait()
            .await
    }

    pub fn commit_chat_rename(
        &self,
        chat_id: &ChatId,
        custom_title: Option<&str>,
        mode: CommitMode,
    ) -> (Option<String>, u64, WriteCommit<Option<ChatRecord>>) {
        let now = now_ms();

        let live_effective_title = (mode == CommitMode::Detached)
            .then(|| {
                self.get_active_chat(chat_id)
                    .map(|active| active.apply_custom_title(custom_title))
            })
            .flatten();

        let (chat_id_write, chat_id_event, custom_owned) = (
            chat_id.clone(),
            chat_id.clone(),
            custom_title.map(str::to_owned),
        );

        let commit = self.commit_write_and_emit(
            mode,
            move |db| {
                Ok(rename_chat_in_db(
                    db,
                    &chat_id_write,
                    custom_owned.as_deref(),
                )?)
            },
            move |updated| {
                updated.as_ref().map(|_| HostEvent::ChatSummaryChanged {
                    chat_id: chat_id_event,
                })
            },
        );

        (live_effective_title, now, commit)
    }

    pub async fn rename_chat(
        &self,
        chat_id: &ChatId,
        custom_title: Option<&str>,
    ) -> Result<Option<ChatRecord>, ChatError> {
        let (_, _, commit) = self.commit_chat_rename(chat_id, custom_title, CommitMode::Await);
        let updated = commit.wait().await?;

        if let Some(ref record) = updated
            && let Some(active) = self.get_active_chat(chat_id)
        {
            let _ = active
                .apply_custom_title_and_sync(record.custom_title.as_deref())
                .await;
        }

        Ok(updated)
    }

    pub async fn is_chat_empty_in_db(&self, chat_id: &ChatId) -> Result<bool, ChatError> {
        let _ = self.db.flush().await;
        let chat_id = chat_id.clone();
        Ok(self
            .db
            .read(move |db| is_chat_empty_in_db_read(db, &chat_id))
            .await?)
    }

    pub async fn reopen_chat_tab_with_empty_check(
        &self,
        chat_id: &ChatId,
        check_empty_chat_id: Option<&ChatId>,
    ) -> Result<(Option<ChatRecord>, bool), ChatError> {
        let _ = self.db.flush().await;
        let (chat_id_write, empty_check_id) = (chat_id.clone(), check_empty_chat_id.cloned());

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

                Ok((db.update_chat(&chat_id_write, &patch)?, source_empty))
            })
            .await?;

        if updated.is_some() {
            self.emit_chat_summary_changed(chat_id);
        }

        Ok((updated, source_empty))
    }

    pub async fn set_chat_lifecycle(
        &self,
        chat_id: &ChatId,
        lifecycle: ChatLifecycle,
    ) -> Result<Option<ChatRecord>, ChatError> {
        let (chat_id_write, now) = (chat_id.clone(), now_ms());

        let updated = self
            .db
            .write(move |db| {
                db.update_chat(
                    &chat_id_write,
                    &ChatRecordPatch {
                        lifecycle: Some(lifecycle),
                        updated_at_ms: Some(now),
                        ..ChatRecordPatch::default()
                    },
                )
            })
            .await?;

        if updated.is_some() {
            self.emit_chat_summary_changed(chat_id);
        }

        Ok(updated)
    }

    async fn read_transcript_page(
        &self,
        op: impl FnOnce(DbRead<'_>) -> Result<TranscriptPage, StorageError> + Send + 'static,
    ) -> Result<TranscriptPage, ChatError> {
        Ok(self
            .db
            .read(move |db| {
                let mut page = op(db)?;
                ensure_items_diffs_precomputed(&mut page.items);
                Ok(page)
            })
            .await?)
    }

    pub async fn load_history_tail(
        &self,
        chat_id: &ChatId,
        page_size: usize,
    ) -> Result<TranscriptPage, ChatError> {
        let chat_id = chat_id.clone();
        self.read_transcript_page(move |db| {
            db.load_transcript_page(TranscriptStorageTarget::Main(&chat_id), None, page_size)
        })
        .await
    }

    /// Serves an older transcript page memory-first from the active chat when available, falling
    /// back to SQLite when the chat is dormant or `before_seq` crosses a partial window boundary.
    pub async fn load_chat_page_before(
        &self,
        chat_id: &ChatId,
        before_seq: usize,
        page_size: usize,
    ) -> Result<TranscriptPage, ChatError> {
        let active_total = if let Some(active) = self.get_active_chat(chat_id) {
            if let Some(mut snapshot) = active.page_before(before_seq, page_size).await {
                ensure_items_diffs_precomputed(&mut snapshot.items);
                return Ok(transcript_page_from_snapshot(snapshot));
            }

            active.transcript_item_count()
        } else {
            0
        };

        let chat_id = chat_id.clone();
        let before_seq_i64 = i64::try_from(before_seq).unwrap_or(i64::MAX);

        let mut page = self
            .read_transcript_page(move |db| {
                db.load_transcript_page(
                    TranscriptStorageTarget::Main(&chat_id),
                    Some(before_seq_i64),
                    page_size,
                )
            })
            .await?;
        page.total_items = page.total_items.max(active_total);

        Ok(page)
    }

    pub async fn load_history_page_before(
        &self,
        chat_id: &ChatId,
        before_seq: i64,
        page_size: usize,
    ) -> Result<TranscriptPage, ChatError> {
        let clamped_before = usize::try_from(before_seq).unwrap_or(0);
        self.load_chat_page_before(chat_id, clamped_before, page_size)
            .await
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
                runtime_handle.spawn(async move {
                    let _ = target_active
                        .load_subagent_history_if_needed(subagent_id)
                        .await;
                });
            }

            return Some((snapshot, handle));
        }

        let (chat_id_read, sub_id_read, limit) = (
            chat_id.clone(),
            subagent_id.clone(),
            page_size.unwrap_or(DEFAULT_PAGE_SIZE),
        );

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

        let (chat_id_read, sub_id_read) = (chat_id.clone(), subagent_id.clone());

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
        match self.get_active_chat(chat_id) {
            Some(active) => active.stop_subagent(subagent_id).await,
            None => Ok(SubagentStopOutcome::NotRunning),
        }
    }

    pub async fn stop_background_task(
        &self,
        chat_id: &ChatId,
        task_id: BackgroundTaskId,
    ) -> Result<SubagentStopOutcome, ChatError> {
        match self.get_active_chat(chat_id) {
            Some(active) => active.stop_background_task(task_id).await,
            None => Ok(SubagentStopOutcome::NotRunning),
        }
    }

    pub async fn outline(&self, chat_id: &ChatId) -> Result<ConversationOutline, ChatError> {
        if let Some(active) = self.get_active_chat(chat_id) {
            let (first_seq, leading_assistant_preview, memory_outline) =
                active.outline_with_window_boundary().await;

            if first_seq == 0 {
                return Ok(memory_outline);
            }

            let chat_id_read = chat_id.clone();

            let db_outline = self
                .db
                .read(move |db| db.get_conversation_outline(&chat_id_read))
                .await?;

            let Some(db_outline) = db_outline else {
                return Ok(memory_outline);
            };

            let mut entries: Vec<_> = db_outline
                .entries
                .into_iter()
                .filter(|entry| entry.seq < first_seq)
                .collect();

            if let (Some(last_older), Some(preview)) =
                (entries.last_mut(), leading_assistant_preview)
            {
                last_older.assistant_preview = Some(preview);
            }

            entries.extend(memory_outline.entries);

            return Ok(ConversationOutline {
                chat_id: memory_outline.chat_id,
                total_items: memory_outline.total_items,
                entries,
            });
        }

        let chat_id_read = chat_id.clone();
        self.db
            .read(move |db| db.get_conversation_outline(&chat_id_read))
            .await?
            .ok_or_else(|| Self::chat_not_found(chat_id))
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
                is_worker_session: false,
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

    pub async fn respond_permission(
        &self,
        chat_id: &ChatId,
        permission_request_id: &str,
        decision: PermissionDecision,
    ) -> Result<(), ChatError> {
        let granted_always = matches!(
            &decision,
            PermissionDecision::Selected { option_id } if option_id == MCP_ALLOW_ALWAYS_OPTION_ID
        );
        self.require_active_chat(chat_id)?
            .respond_permission(permission_request_id, decision)
            .await?;

        if granted_always {
            self.for_each_active_chat(|chat| {
                if &chat.chat_id() != chat_id {
                    chat.auto_approve_allowed_mcp_permissions();
                }
            });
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

    pub async fn clear_queued_prompt_editing(&self, chat_id: &ChatId) -> Result<bool, ChatError> {
        match self.get_active_chat(chat_id) {
            Some(active) => active.clear_queued_prompt_editing().await,
            None => Ok(false),
        }
    }

    delegate_active_chat! {
        req_unit pause_queue();
        req_unit clear_queue();
        req_ok_async set_artifact_status(artifact_id: &str, status: ArtifactStatus) -> bool;
        req_ok_async remove_queued_prompt(item_id: &str) -> bool;
        req_ok_async move_queued_prompt(item_id: &str, delta: isize) -> bool;
        req_async submit_prompt(text: String, attachments: Vec<BlobRef>, references: Vec<FileReference>) -> ();
        req_async reopen_async_question(message_id: &str) -> ();
        req_async respond_url(elicitation_request_id: &str, decision: UrlDecision) -> ();
        req_async update_queued_prompt(item_id: &str, text: String, attachments: Vec<BlobRef>, references: Vec<FileReference>) -> bool;
        req_async set_queued_prompt_editing(item_id: &str, editing: bool) -> bool;
        req_async resume_queue() -> ();
        req_async cancel_turn() -> ();
        req_async set_mode(mode_id: String) -> ();
        req_async set_config_option(config_id: String, value: String) -> ();
        req_async steer_prompt(text: String, attachments: Vec<BlobRef>, references: Vec<FileReference>) -> ();
        req_async steer_queued_prompt(item_id: &str) -> ();
    }

    pub async fn shutdown(&self) {
        self.quota_service.shutdown();
        self.token_usage_service.shutdown();
        drop(self.quota_actor_runner.lock().take());
        drop(self.token_usage_actor_runner.lock().take());
        let chats: Vec<Arc<ActiveChat>> =
            self.active_chats.lock().drain().map(|(_, v)| v).collect();

        for chat in chats {
            chat.close().await;
        }

        self.harnesses.shutdown_all().await;

        if let Some(factory) = &self.client_factory {
            factory.shutdown().await;
        }

        // Drop any unstarted runner before calling shutdown so we never await a reply from
        // an actor that was never spawned (e.g. shutdown called before or on failed startup).
        if self.shared_mcp_actor_runner.lock().take().is_none() {
            self.shared_mcp_service.shutdown().await;
        }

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

fn transcript_page_from_snapshot(snapshot: ChatSnapshot) -> TranscriptPage {
    let start_index = snapshot.cursor.start_index;
    let has_more_before = start_index > 0;

    let (first_seq, last_seq) = if snapshot.items.is_empty() {
        (None, None)
    } else {
        let first = start_index as i64;
        let last = start_index.saturating_add(snapshot.items.len().saturating_sub(1)) as i64;
        (Some(first), Some(last))
    };

    TranscriptPage {
        items: snapshot.items,
        first_seq,
        last_seq,
        has_more_before,
        total_items: snapshot.cursor.total_items,
    }
}

fn is_chat_empty_in_db_read(db: DbRead<'_>, chat_id: &ChatId) -> Result<bool, StorageError> {
    if db
        .load_transcript_page(TranscriptStorageTarget::Main(chat_id), None, 1)
        .is_ok_and(|tail| tail.total_items > 0)
    {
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

struct RuntimeTokenUsageBackend {
    harnesses: Arc<HarnessRegistry>,
}

impl TokenUsageProbeBackend for RuntimeTokenUsageBackend {
    fn resolve_context(&self) -> BoxFuture<'_, Result<ResolvedTokenUsageContext, ChatError>> {
        Box::pin(async move {
            let env = LoginShellEnv::resolve_async().await;
            let cwd = resolve_home_dir()
                .or_else(|| env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("."));

            Ok(ResolvedTokenUsageContext {
                env,
                cwd,
                timezone: resolve_local_timezone(),
                extra_silent_env: self.harnesses.collect_silent_probe_env(),
            })
        })
    }
}

struct RuntimeQuotaBackend {
    runtime: Weak<ChatRuntime>,
    harnesses: Arc<HarnessRegistry>,
}

impl QuotaProbeBackend for RuntimeQuotaBackend {
    fn harnesses(&self) -> &Arc<HarnessRegistry> {
        &self.harnesses
    }

    fn list_providers(&self) -> BoxFuture<'_, Result<Vec<ProviderConfig>, ChatError>> {
        Box::pin(async move {
            match self.runtime.upgrade() {
                Some(rt) => rt.list_providers().await,
                None => Ok(Vec::new()),
            }
        })
    }

    fn resolve_probe_env(
        &self,
        provider: ProviderConfig,
    ) -> BoxFuture<'_, Result<QuotaProbeEnv, ChatError>> {
        Box::pin(async move {
            let rt = self
                .runtime
                .upgrade()
                .ok_or_else(|| ChatError::not_ready("Chat runtime has been shut down"))?;

            let (env_overrides, unset_env) = rt.resolve_provider_env(&provider).await?;
            let mut env = LoginShellEnv::resolve_async().await;

            apply_resolved_env(
                &mut env,
                &EffectiveProviderEnv {
                    overrides: env_overrides.clone(),
                    unset_env: unset_env.clone(),
                },
            );

            if let Some(harness) = self.harnesses.get(provider.ty()) {
                harness
                    .config_ops()
                    .apply_dir_env(&mut env, &provider.options);
            }

            Ok(QuotaProbeEnv {
                env,
                env_overrides,
                unset_env,
                cwd: env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
                debug_log_path: resolve_provider_debug_log_path(
                    rt.debug_log_dir.as_deref(),
                    &provider,
                    now_ms(),
                ),
            })
        })
    }

    fn active_client_for_provider(&self, provider_id: &ProviderId) -> Option<SharedAgentClient> {
        let rt = self.runtime.upgrade()?;
        let chats = rt.active_chats.lock();
        chats
            .values()
            .find_map(|active| active.live_client_if_provider(provider_id))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use nmd_agent_core::harness::MockHarness;
    use nmd_base::id::BotId;
    use nmd_protocol::workspace::WorkspaceType;
    use nmd_storage::mcp::{McpServerScope, McpTransportConfig};
    use nmd_storage::provider::HarnessOptions;
    use rmcp::model::{CallToolResult, JsonObject, Tool};
    use serde_json::{Map, Value, json};
    use tempfile::TempDir;
    use tokio::time::timeout;

    use super::*;
    use crate::client_factory::resolve_provider_debug_log_path;
    use crate::host_events::HostAttentionType;
    use crate::mcp::{
        BuiltinMcpGrant, HTML_RENDER_MCP_SERVER_NAME, SharedMcpState, post_mcp_loopback_request,
    };

    fn test_runtime_config(dir: &TempDir) -> ChatRuntimeConfig {
        let db = Database::open_in_memory().expect("in-memory sqlite");
        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
        let html_renders =
            Arc::new(HtmlRenderStore::open(dir.path().join("html")).expect("html renders"));

        ChatRuntimeConfig::new(
            db,
            blobs,
            html_renders,
            MockHarness::registry_with_default_profiles(),
        )
    }

    async fn started_test_runtime() -> (TempDir, Arc<ChatRuntime>) {
        let dir = TempDir::new().expect("temp dir");
        let runtime = ChatRuntime::start(test_runtime_config(&dir))
            .await
            .expect("start runtime");
        (dir, runtime)
    }

    fn test_workspace(
        id: &str,
        name: &str,
        root_path: String,
        bot_id: Option<BotId>,
    ) -> WorkspaceConfig {
        WorkspaceConfig {
            id: WorkspaceId::from(id),
            name: name.to_string(),
            root_path,
            additional_dirs: Vec::new(),
            trust_policy: None,
            default_provider_id: None,
            workspace_type: if bot_id.is_some() {
                WorkspaceType::BotHome
            } else {
                WorkspaceType::Standard
            },
            bot_id,
            temporary: false,
            pinned: false,
            created_at_ms: 1,
            updated_at_ms: 1,
        }
    }

    #[test]
    fn resolve_provider_debug_log_path_respects_debug_log_flag() {
        let mut antigravity = MockHarness::registry_with_default_profiles()
            .default_builtin_providers()
            .into_iter()
            .find(|p| p.ty() == ProviderType::Antigravity)
            .expect("antigravity builtin");

        antigravity.options.debug_log = true;

        let log_dir = PathBuf::from("/tmp/nmd-logs");
        let log_path = resolve_provider_debug_log_path(Some(&log_dir), &antigravity, 12345)
            .expect("debug log path");
        assert_eq!(log_path, log_dir.join("antigravity-12345.log"));

        let generic_acp = ProviderConfig {
            id: ProviderId::from("custom-acp"),
            name: "Custom ACP".to_string(),
            icon: "acp".to_string(),
            accent_color: None,
            enabled: true,
            is_builtin: false,
            options: HarnessOptions {
                command: "my-acp".to_string(),
                args: vec!["--stdio".to_string()],
                ..HarnessOptions::default_for(ProviderType::Acp)
            },
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: 9,
        };

        assert_eq!(
            resolve_provider_debug_log_path(Some(&log_dir), &generic_acp, 999),
            None
        );
    }

    #[tokio::test]
    async fn attach_chat_preserves_live_chat_and_lifecycle_state_prunes_cleanly() {
        let (dir, runtime) = started_test_runtime().await;

        let ws = test_workspace(
            "ws-lifecycle",
            "Lifecycle WS",
            dir.path().to_string_lossy().into_owned(),
            None,
        );

        runtime
            .upsert_workspace(&ws, None)
            .await
            .expect("insert ws");

        let claude = runtime
            .ensure_default_providers()
            .await
            .expect("seed default providers")
            .into_iter()
            .find(|p| p.ty() == ProviderType::Claude)
            .expect("claude builtin");

        let chat_id = runtime
            .create_local_chat(&ws.id, &claude, ws.root_path, Some("Lifecycle Test".into()))
            .await
            .expect("create local chat")
            .chat_id;

        let _ = runtime
            .attach_chat(&chat_id, Some(20))
            .await
            .expect("first attach");
        let first_active = runtime.get_active_chat(&chat_id).expect("registered");
        let _ = runtime
            .attach_chat(&chat_id, Some(20))
            .await
            .expect("second attach");

        assert!(Arc::ptr_eq(
            &first_active,
            &runtime.get_active_chat(&chat_id).expect("still registered")
        ));

        let epoch1 = runtime.begin_hibernate_chat(&chat_id);
        assert_eq!(runtime.chat_lifecycle_states.lock().len(), 1);
        runtime.finish_hibernate_chat(&chat_id, epoch1).await;
        assert!(runtime.chat_lifecycle_states.lock().is_empty());

        let epoch2 = runtime.begin_hibernate_chat(&chat_id);
        assert!(epoch2 > epoch1);
        runtime.finish_hibernate_chat(&chat_id, epoch1).await;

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
        let (dir, runtime) = started_test_runtime().await;

        let provider = runtime
            .harnesses()
            .default_builtin_providers()
            .into_iter()
            .next()
            .expect("builtin");

        let stdio =
            |id: &str, name: &str, cmd: &str, args: Vec<String>, share: bool| McpServerConfig {
                id: McpServerId::from(id),
                name: name.to_string(),
                scope: McpServerScope::Global,
                workspace_id: None,
                enabled: true,
                updated_at_ms: 1,
                transport: McpTransportConfig::Stdio {
                    command: cmd.to_string(),
                    args,
                    env: Vec::new(),
                    share_via_http: share,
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
                vec![
                    stdio(
                        "broken-shared",
                        "broken_mcp",
                        "nonexistent-shared-mcp-binary-99999",
                        Vec::new(),
                        true,
                    ),
                    stdio(
                        "plain-stdio",
                        "plain_mcp",
                        "node",
                        vec!["ok.js".into()],
                        false,
                    ),
                ],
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
                    let ctx = (name == "bot_ping")
                        .then_some(grant.bot_context.as_ref())
                        .flatten()?;

                    Some(CallToolResult::structured(json!({
                        "pong": ctx.bot_id.as_str(),
                        "mode": ctx.mode.as_str(),
                    })))
                })
            }
        }

        let dir = TempDir::new().expect("temp dir");
        let runtime = ChatRuntime::new(test_runtime_config(&dir));
        runtime.register_builtin_tool_provider(Arc::new(PingProvider));
        runtime.start_services().await.expect("start services");

        let bot_id = BotId::from("bot-runtime-test");

        let ws = test_workspace(
            "ws-bot-home",
            "Bot Home",
            dir.path().to_string_lossy().into_owned(),
            Some(bot_id.clone()),
        );

        runtime
            .upsert_workspace(&ws, None)
            .await
            .expect("save bot ws");
        let (_dirs, resolved_bot_id) = runtime
            .resolve_workspace_session_context(&ws.id, &ws.root_path)
            .await
            .expect("resolve context");
        assert_eq!(resolved_bot_id, Some(bot_id.clone()));

        let provider = runtime
            .harnesses()
            .default_builtin_providers()
            .into_iter()
            .next()
            .expect("builtin");

        let merged = runtime
            .prepare_chat_mcp_servers(
                &provider,
                &ChatId::from("chat-bot-1"),
                &ws.root_path,
                &[],
                false,
                Some(BotMcpContext {
                    bot_id,
                    mode: BotSessionMode::Normal,
                    is_worker_session: false,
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
            workspace_id: ws.id,
            chat_title: "Scout".to_string(),
            ty: HostAttentionType::QuestionAsked,
            title: "Scout · Needs you".to_string(),
            body: "Approve deploy?".to_string(),
            at_ms: 42,
        });

        match events_rx.try_recv().expect("attention event") {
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
        async fn wait_ev(
            rx: &mut broadcast::Receiver<HostEvent>,
            pred: impl Fn(&HostEvent) -> bool,
        ) {
            loop {
                let ev = timeout(Duration::from_secs(5), rx.recv())
                    .await
                    .expect("timed out waiting for host event")
                    .expect("host event channel open");

                if pred(&ev) {
                    return;
                }
            }
        }

        let (dir, runtime) = started_test_runtime().await;

        let claude = runtime
            .ensure_default_providers()
            .await
            .expect("seed providers")
            .into_iter()
            .find(|p| p.ty() == ProviderType::Claude)
            .expect("claude builtin");

        let mut rx = runtime.subscribe_host_events();

        let ws = test_workspace(
            "ws-post-commit",
            "Post Commit",
            dir.path().to_string_lossy().into_owned(),
            None,
        );
        let _ = runtime.commit_workspace_upsert(ws.clone(), None, CommitMode::Detached);
        wait_ev(&mut rx, |ev| matches!(ev, HostEvent::WorkspacesChanged)).await;

        assert!(
            runtime
                .list_workspaces()
                .await
                .expect("list")
                .iter()
                .any(|e| e.id == ws.id)
        );

        let record = new_local_chat_record(&ws.id, &claude, ws.root_path.clone(), Some("Initial"));
        let chat_id = record.chat_id.clone();
        let is_summary = |ev: &HostEvent| matches!(ev, HostEvent::ChatSummaryChanged { chat_id: id } if id == &chat_id);

        let _ = runtime.commit_local_chat(record, CommitMode::Detached);
        wait_ev(&mut rx, is_summary).await;
        assert_eq!(
            runtime.get_chat(&chat_id).await.unwrap().unwrap().title,
            "Initial"
        );

        let _ = runtime.commit_chat_rename(&chat_id, Some("Renamed"), CommitMode::Detached);
        wait_ev(&mut rx, is_summary).await;

        assert_eq!(
            runtime
                .get_chat(&chat_id)
                .await
                .unwrap()
                .unwrap()
                .custom_title
                .as_deref(),
            Some("Renamed")
        );

        let _ = runtime.begin_hibernate_chat(&chat_id);
        wait_ev(&mut rx, is_summary).await;

        assert!(
            runtime
                .get_chat(&chat_id)
                .await
                .unwrap()
                .unwrap()
                .hibernated
        );

        let _ = runtime.commit_chat_tab_op(&chat_id, ChatTabOp::Delete, CommitMode::Detached);

        wait_ev(
            &mut rx,
            |ev| matches!(ev, HostEvent::ChatDeleted { chat_id: id } if id == &chat_id),
        )
        .await;

        assert!(runtime.get_chat(&chat_id).await.unwrap().is_none());

        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn partial_window_outline_merges_sqlite_turns_and_page_before_falls_back() {
        use nmd_base::id::TranscriptItemId;
        use nmd_chat_core::InitialTranscriptWindow;
        use nmd_protocol::chat::{AssistantMessageItem, UserMessageItem};

        use crate::active_chat::ActiveChatInit;
        use crate::agent_client::ClientCapabilities;

        let (dir, runtime) = started_test_runtime().await;

        let ws = test_workspace(
            "ws-partial-rt",
            "Partial RT",
            dir.path().to_string_lossy().into_owned(),
            None,
        );

        runtime
            .upsert_workspace(&ws, None)
            .await
            .expect("insert ws");

        let claude = runtime
            .ensure_default_providers()
            .await
            .expect("seed providers")
            .into_iter()
            .find(|p| p.ty() == ProviderType::Claude)
            .expect("claude builtin");

        let record = runtime
            .create_local_chat(
                &ws.id,
                &claude,
                ws.root_path.clone(),
                Some("Partial".into()),
            )
            .await
            .expect("create local chat");
        let chat_id = record.chat_id.clone();

        let make_user = |id: &str, turn: u32, text: &str| {
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from(id),
                turn,
                text: text.to_string(),
                attachments: Vec::new(),
                references: None,
                async_question_replies: None,
                created_at_ms: u64::from(turn) * 100,
            }))
        };

        let make_asst = |id: &str, turn: u32, text: &str| {
            TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                id: TranscriptItemId::from(id),
                turn,
                text: text.to_string(),
                images: None,
                async_questions: None,
                streaming: false,
                created_at_ms: u64::from(turn) * 100 + 1,
            }))
        };

        // Persist 7 rows: turn 1 (0..2), turn 2 user (2) + assistant (3), turn 3 (4..6), turn 4 user (6).
        let persisted = vec![
            make_user("u1", 1, "first"),
            make_asst("a1", 1, "reply 1"),
            make_user("u2", 2, "second"),
            make_asst("a2", 2, "reply 2 live"),
            make_user("u3", 3, "third"),
            make_asst("a3", 3, "reply 3"),
            make_user("u4", 4, "fourth"),
        ];

        let chat_write = chat_id.clone();
        let persisted_write = persisted.clone();

        runtime
            .db()
            .write(move |db| db.replace_transcript(&chat_write, &persisted_write))
            .await
            .expect("seed transcript");

        // Hydrate active chat starting at first_seq = 3 (starts with turn 2's assistant message!).
        let init = ActiveChatInit {
            record,
            initial_window: InitialTranscriptWindow::PersistedTail {
                first_seq: 3,
                total_items: persisted.len(),
                items: persisted[3..].to_vec(),
            },
            initial_slots: ViewSlots::default(),
            capabilities: ClientCapabilities::default(),
            client: None,
            events_rx: None,
            publisher_config: ViewPublisherConfig::default(),
            db: runtime.db().clone(),
            blobs: Arc::clone(runtime.blobs()),
            thought_level_memory: None,
            mcp_approvals: None,
            auto_allow_mcp_in_auto_mode: false,
            prompt_injector: None,
            host_events: Some(runtime.host_events().clone()),
            harnesses: Arc::clone(runtime.harnesses()),
        };
        let active = ActiveChat::open(init).await;
        runtime.register_active_chat(chat_id.clone(), Arc::clone(&active));

        // Partial window must return None from full_items_if_complete.
        assert!(runtime.full_items_if_complete(&chat_id).await.is_none());

        // Outline merges turns 1..2 from SQLite with turns 3..4 from memory with exact abs seqs.
        let outline = runtime.outline(&chat_id).await.expect("merged outline");

        assert_eq!(outline.total_items, 7);
        assert_eq!(outline.entries.len(), 4);
        assert_eq!(
            outline
                .entries
                .iter()
                .map(|entry| (entry.turn, entry.seq, entry.user_preview.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (1, 0, "first"),
                (2, 2, "second"),
                (3, 4, "third"),
                (4, 6, "fourth"),
            ]
        );
        assert_eq!(
            outline.entries[1].assistant_preview.as_deref(),
            Some("reply 2 live")
        );

        // Memory-first load_chat_page_before serves items >= first_seq from memory and falls back
        // to SQLite when before_seq <= first_seq.
        let mem_page = runtime
            .load_chat_page_before(&chat_id, 7, 2)
            .await
            .expect("in-memory page");
        assert_eq!(mem_page.first_seq, Some(5));
        assert_eq!(mem_page.last_seq, Some(6));
        assert_eq!(mem_page.total_items, 7);
        assert!(mem_page.has_more_before);

        let db_page = runtime
            .load_history_page_before(&chat_id, 3, 2)
            .await
            .expect("sqlite fallback page");
        assert_eq!(db_page.first_seq, Some(1));
        assert_eq!(db_page.last_seq, Some(2));
        assert_eq!(db_page.total_items, 7);
        assert!(db_page.has_more_before);
        assert_eq!(db_page.items[0].id().as_str(), "a1");
        assert_eq!(db_page.items[1].id().as_str(), "u2");

        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn resolve_probe_env_and_background_task_env_prioritize_config_dir_and_merge_global_env()
    {
        use nmd_agent_core::harness::{HarnessDescriptor, HarnessUiSpec, MockHarness};
        use nmd_storage::provider::{
            ProviderAuthGuidanceTemplate, ProviderDirFieldSpec, ProviderEnvVar,
        };

        static CLAUDE_DIR_DESCRIPTOR: HarnessDescriptor = HarnessDescriptor {
            ty: ProviderType::Claude,
            id_prefix: "claude",
            display_name: "Claude",
            profile_default_name: "Claude",
            default_icon: "claude",
            default_accent_color: "#D97757",
            default_command_hint: "claude",
            builtin_default_profile: None,
            ui: HarnessUiSpec::native(
                Some(ProviderDirFieldSpec {
                    env_var: "CLAUDE_CONFIG_DIR",
                    i18n_label_key: "dir",
                }),
                &[],
            ),
            auth_guidance: ProviderAuthGuidanceTemplate {
                default_binary: None,
                login_subcommand: None,
                api_key_env_var: None,
                custom_hint_i18n_key: None,
            },
            quick_env_presets: &[],
            silent_probe_env: &[],
            instruction_shims: &[],
        };

        let dir = TempDir::new().expect("temp dir");
        let db = Database::open_in_memory().expect("in-memory sqlite");
        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
        let html_renders =
            Arc::new(HtmlRenderStore::open(dir.path().join("html")).expect("html renders"));

        let harnesses = Arc::new(HarnessRegistry::from_harnesses(vec![Arc::new(
            MockHarness::new(ProviderType::Claude).with_descriptor(&CLAUDE_DIR_DESCRIPTOR),
        )]));

        let runtime =
            ChatRuntime::start(ChatRuntimeConfig::new(db, blobs, html_renders, harnesses))
                .await
                .expect("start runtime");

        runtime
            .set_global_env(&[
                ProviderEnvVar {
                    id: "g-dir".to_string(),
                    name: "CLAUDE_CONFIG_DIR".to_string(),
                    value: "/wrong-global-dir".to_string(),
                    enabled: true,
                    sensitive: false,
                    unset: None,
                    redacted: None,
                },
                ProviderEnvVar {
                    id: "g-ag".to_string(),
                    name: "AG_HOME".to_string(),
                    value: "/custom-global-ag".to_string(),
                    enabled: true,
                    sensitive: false,
                    unset: None,
                    redacted: None,
                },
            ])
            .await
            .expect("save global env");

        let provider = ProviderConfig {
            id: ProviderId::from("claude-dir-precedence"),
            name: "Claude Dir".to_string(),
            icon: "claude".to_string(),
            accent_color: None,
            enabled: true,
            is_builtin: false,
            options: HarnessOptions {
                config_dir: "/expected-config-dir".to_string(),
                ..HarnessOptions::default_for(ProviderType::Claude)
            },
            env: vec![ProviderEnvVar {
                id: "p-unset".to_string(),
                name: "CLAUDE_CONFIG_DIR".to_string(),
                value: String::new(),
                enabled: true,
                sensitive: false,
                unset: Some(true),
                redacted: None,
            }],
            models: None,
            prompt_cache_ttl: None,
            sort_order: 0,
        };

        let saved_provider = provider.clone();

        runtime
            .db()
            .write(move |db| db.upsert_provider(&saved_provider, 1))
            .await
            .expect("seed provider");

        let quota_backend = RuntimeQuotaBackend {
            runtime: Arc::downgrade(&runtime),
            harnesses: Arc::clone(runtime.harnesses()),
        };

        let probe_env = quota_backend
            .resolve_probe_env(provider.clone())
            .await
            .expect("resolve_probe_env");
        assert_eq!(
            probe_env.env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
            Some("/expected-config-dir")
        );

        let bg_env_with_provider = runtime
            .resolve_background_task_env(Some(provider.id.clone()))
            .await;

        assert_eq!(
            bg_env_with_provider
                .get("CLAUDE_CONFIG_DIR")
                .map(String::as_str),
            Some("/expected-config-dir")
        );

        let bg_env_without_provider = runtime.resolve_background_task_env(None).await;
        assert_eq!(
            bg_env_without_provider.get("AG_HOME").map(String::as_str),
            Some("/custom-global-ag")
        );

        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn unstarted_runtime_shutdown_returns_immediately_without_hanging() {
        use tokio::time::timeout;

        let dir = TempDir::new().expect("temp dir");
        let db = Database::open_in_memory().expect("in-memory sqlite");
        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
        let html_renders =
            Arc::new(HtmlRenderStore::open(dir.path().join("html")).expect("html renders"));

        let runtime = ChatRuntime::new(ChatRuntimeConfig::new(
            db,
            blobs,
            html_renders,
            Arc::new(HarnessRegistry::from_harnesses(vec![Arc::new(
                MockHarness::new(ProviderType::Claude),
            )])),
        ));

        timeout(Duration::from_secs(2), runtime.shutdown())
            .await
            .expect("shutdown on unstarted ChatRuntime must not hang");
    }

    #[tokio::test]
    async fn model_discovery_ignores_stale_results_and_provider_save_invalidates_quota_once() {
        use std::slice;
        use std::sync::atomic::AtomicUsize;

        use nmd_agent_core::harness::{
            Harness, HarnessQuota, MockHarness, QuotaProbeContext, QuotaProbeOutcome,
        };
        use nmd_protocol::provider::DiscoveredProviderModel;
        use nmd_protocol::quota::ProviderQuotaSnapshot;
        use tokio::sync::Notify;
        use tokio::time::sleep;

        struct CountingQuota {
            invalidations: Arc<AtomicUsize>,
        }

        impl HarnessQuota for CountingQuota {
            fn probe<'a>(
                &'a self,
                ctx: QuotaProbeContext<'a>,
            ) -> BoxFuture<'a, Result<QuotaProbeOutcome, ChatError>> {
                let id = ctx.provider.id.clone();
                Box::pin(async move {
                    Ok(QuotaProbeOutcome {
                        snapshot: ProviderQuotaSnapshot::idle(id, ProviderType::Claude),
                    })
                })
            }

            fn invalidate_cache(&self, _provider_id: Option<&ProviderId>) {
                self.invalidations.fetch_add(1, Ordering::SeqCst);
            }
        }

        let make_model = |slug: &str| DiscoveredProviderModel {
            slug: slug.to_string(),
            name: slug.to_string(),
            description: None,
            is_default: None,
            options: None,
        };

        let quota_invalidations = Arc::new(AtomicUsize::new(0));
        let old_started = Arc::new(Notify::new());
        let release_old = Arc::new(Notify::new());
        let old_started_cb = Arc::clone(&old_started);
        let release_old_cb = Arc::clone(&release_old);

        let claude_harness = Arc::new(
            MockHarness::new(ProviderType::Claude)
                .with_quota(Arc::new(CountingQuota {
                    invalidations: Arc::clone(&quota_invalidations),
                }))
                .with_discover_models_fn(move |req| {
                    let cmd = req.provider.options.command.clone();
                    let started = Arc::clone(&old_started_cb);
                    let release = Arc::clone(&release_old_cb);

                    Box::pin(async move {
                        if cmd == "old-cmd" {
                            started.notify_one();
                            release.notified().await;
                            return Ok(vec![make_model("old-model")]);
                        }

                        Ok(vec![make_model("new-model")])
                    })
                }),
        );

        let mut harnesses: Vec<Arc<dyn Harness>> =
            vec![Arc::clone(&claude_harness) as Arc<dyn Harness>];

        for ty in [
            ProviderType::Antigravity,
            ProviderType::Codex,
            ProviderType::Dsh,
            ProviderType::Acp,
        ] {
            harnesses.push(Arc::new(MockHarness::new(ty)));
        }

        let dir = TempDir::new().expect("temp dir");
        let db = Database::open_in_memory().expect("in-memory sqlite");
        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
        let html_renders =
            Arc::new(HtmlRenderStore::open(dir.path().join("html")).expect("html renders"));

        let runtime = ChatRuntime::start(ChatRuntimeConfig::new(
            db,
            blobs,
            html_renders,
            Arc::new(HarnessRegistry::from_harnesses(harnesses)),
        ))
        .await
        .expect("start runtime");

        let provider_id = ProviderId::from("claude-race");

        let mut provider = ProviderConfig {
            id: provider_id.clone(),
            name: "Claude Race".to_string(),
            icon: "claude".to_string(),
            accent_color: None,
            enabled: true,
            is_builtin: false,
            options: HarnessOptions {
                command: "old-cmd".to_string(),
                ..HarnessOptions::default_for(ProviderType::Claude)
            },
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: 0,
        };

        let seed = provider.clone();

        runtime
            .db()
            .write(move |db| db.upsert_provider(&seed, 1))
            .await
            .expect("seed provider");

        // 1. Start an older discovery request (`old-cmd`) and pause it in flight.
        let rt_old = Arc::clone(&runtime);
        let pid_old = provider_id.clone();
        let old_task = tokio::spawn(async move { rt_old.refresh_provider_models(&pid_old).await });
        old_started.notified().await;

        // 2. Save a modified config (`new-cmd`): pool & quota cache must each invalidate once.
        provider.options.command = "new-cmd".to_string();
        runtime
            .save_providers_batch(slice::from_ref(&provider))
            .await
            .expect("save modified provider");

        // Allow the quota actor task to process the single invalidation command.
        sleep(Duration::from_millis(50)).await;
        assert_eq!(claude_harness.invalidate_calls(), 1);
        assert_eq!(quota_invalidations.load(Ordering::SeqCst), 1);

        // 3. Run and finish the newer discovery (`new-cmd`), then release the stale (`old-cmd`).
        let new_outcome = runtime
            .refresh_provider_models(&provider_id)
            .await
            .expect("new discovery");
        assert!(!new_outcome.stale);
        assert_eq!(new_outcome.models.len(), 1);
        assert_eq!(new_outcome.models[0].slug, "new-model");

        release_old.notify_one();
        let old_outcome = old_task
            .await
            .expect("join old task")
            .expect("old discovery");
        assert!(old_outcome.stale);

        let cached = runtime.load_provider_discovered_models(&provider_id).await;
        assert_eq!(
            cached.iter().map(|m| m.slug.as_str()).collect::<Vec<_>>(),
            vec!["new-model"]
        );

        runtime.shutdown().await;
    }
}
