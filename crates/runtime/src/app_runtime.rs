use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use nmd_protocol::chat::{
    ArtifactStatus, BackgroundTaskOutputSnapshot, BlobRef, ChatBackendMeta, ChatConfigOption,
    ChatPatch, ChatPhase, ChatSnapshot, ConversationOutline, FileReference,
    MCP_ALLOW_ALWAYS_OPTION_ID, PendingNativeFork, RewindScope, StoredComposerDraft,
    SubagentStopOutcome, SubagentStreamEvent, SubagentViewSnapshot, TranscriptItem, ViewSlots,
};
use nmd_protocol::error::DomainErrorCode;
use nmd_protocol::id::{
    BackgroundTaskId, ChatId, ExternalChatId, ProviderId, SubagentId, TranscriptItemId, WorkspaceId,
};
use nmd_protocol::mcp::{McpServerApproval, McpServerConfig};
use nmd_protocol::provider::{
    ACP_PRESETS, AntigravityProviderOptions, BUILTIN_ANTIGRAVITY_PROVIDER_ID,
    BUILTIN_CLAUDE_CODE_PROVIDER_ID, BUILTIN_CODEX_PROVIDER_ID, BUILTIN_DSH_PROVIDER_ID,
    ClaudeProviderOptions, CodexProviderOptions, DiscoveredProviderModel, DshProviderOptions,
    ProviderConfig, ProviderEnvVar, ProviderKind, ProviderModelSettings, ProviderOptions,
    ProviderStatusSnapshot,
};
use nmd_protocol::state::{
    AppPreferencesPatch, DesktopUiStatePatch, PatchedAppState, PersistedAppState,
};
use nmd_protocol::workspace::{
    ChatKind, ChatLifecycle, ExternalChatSyncState, ExternalChatSyncStatus, WorkspaceConfig,
};
use nmd_storage::blob_store::BlobStore;
use nmd_storage::database::SqliteDatabase;
use nmd_storage::html_render_store::HtmlRenderStore;
use nmd_storage::records::{
    ChatDeleteOptions, ChatListFilter, ChatRecord, ChatRecordPatch, TranscriptPage,
    TranscriptSliceFilter,
};
use nmd_storage::secret_cipher::{
    SecretCipher, SecretScope, prepare_env_vars_for_storage, redact_env_vars_for_client,
};
use parking_lot::Mutex;
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{Mutex as AsyncMutex, OnceCell, OwnedMutexGuard, broadcast, mpsc};
use tokio::time::timeout;
use tracing::warn;
use uuid::Uuid;

use crate::acp::{AcpClient, AcpDialect, AcpLaunchConfig};
use crate::active_chat::{ActiveChat, ActiveChatInit, RewindRuntimeOutcome};
use crate::agent_client::{
    BoxFuture, ClientCapabilities, ClientEvent, PermissionDecision, QuestionDecision,
    SharedAgentClient, UrlDecision, build_workspace_roots, normalize_chat_title,
    sanitize_additional_dirs,
};
use crate::background_task_output::load_background_task_output_blocking;
use crate::builtin_mcp::{BuiltinMcpGrant, BuiltinMcpServer, HTML_RENDER_MCP_SERVER_NAME};
use crate::claude::{ClaudeClient, ClaudeLaunchConfig};
use crate::codex::{CodexClient, CodexPoolKey, CodexProcessPool, ProcessCodexConnector};
use crate::dsh::normalize::compute_dsh_mcp_fingerprint;
use crate::dsh::{DshClient, DshPoolKey, DshProcessPool, ProcessDshConnector};
use crate::error::RuntimeError;
use crate::external_sessions::jsonl::read_file_watermark;
use crate::external_sessions::{
    DiscoveredRemoteChat, hydrate_external_chat_file, inspect_chat_external_sync,
    resolve_resume_cwd,
};
use crate::handoff::{DEFAULT_HANDOFF_CHAR_BUDGET, build_fork_handoff_digest};
use crate::host_events::{HostEvent, HostEventBus, spawn_chat_event_observer};
use crate::mcp_approvals::McpApprovalStore;
use crate::provider_ops::{
    antigravity_args_have_endpoint, codex_models_to_discovered, dsh_catalog_to_discovered,
    extract_discovered_models_from_config_options, is_chat_phase_working,
    is_provider_runtime_equal, resolve_effective_provider_env,
    verify_provider_draft as run_verify_provider_draft,
};
use crate::stdio_transport::StdioTransportConfig;
use crate::subagent_coordinator::{
    SubagentStreamHandle, load_dormant_subagent_page, load_dormant_subagent_snapshot,
};
use crate::thought_level_memory::{
    ModelThoughtLevelMemory, collect_changed_model_thought_level_slugs,
    did_provider_default_thought_level_change,
};
use crate::time::now_ms;
use crate::view_publisher::{DEFAULT_COALESCE_MS, DEFAULT_PAGE_SIZE, ViewPublisherConfig};
use crate::workspace::{GitBranchReader, WorkspaceFileIndex, resolve_effective_mcp_servers};

const MAX_HYDRATED_TRANSCRIPT_ITEMS: usize = 50_000;
const MODEL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug)]
pub struct ClientSpawnRequest {
    pub provider: ProviderConfig,
    pub cwd: PathBuf,
    pub additional_dirs: Vec<String>,
    pub env_overrides: BTreeMap<String, String>,
    pub unset_env: Vec<String>,
    pub mcp_servers: Vec<McpServerConfig>,
    pub mcp_bridge_binary: Option<String>,
    pub debug_log_path: Option<PathBuf>,
}

/// Factory creating provider-specific `AgentClient` instances. Tests can supply an in-memory
/// implementation while production uses `DefaultAgentClientFactory`.
pub trait AgentClientFactory: Send + Sync {
    fn spawn_client(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<
        '_,
        Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), RuntimeError>,
    >;

    fn discover_provider_models(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<'_, Result<Vec<DiscoveredProviderModel>, RuntimeError>> {
        Box::pin(async move {
            let cwd = request.cwd.to_string_lossy().into_owned();
            let (client, _events_rx) = self.spawn_client(request).await?;

            let discovered = timeout(MODEL_DISCOVERY_TIMEOUT, async {
                client.initialize().await?;

                let started = client.start_chat(cwd, Vec::new(), Vec::new()).await?;

                Ok::<Vec<DiscoveredProviderModel>, RuntimeError>(
                    extract_discovered_models_from_config_options(&started.config_options),
                )
            })
            .await;

            client.close().await;

            match discovered {
                Ok(result) => result,
                Err(_) => Err(RuntimeError::internal(
                    "Timed out discovering provider models",
                )),
            }
        })
    }

    fn invalidate_provider_pools<'a>(
        &'a self,
        _provider_id: Option<&'a ProviderId>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

pub struct DefaultAgentClientFactory {
    codex_pool: Arc<CodexProcessPool>,
    dsh_pool: Arc<DshProcessPool>,
}

impl DefaultAgentClientFactory {
    pub fn new() -> Self {
        Self::with_pools(
            CodexProcessPool::new(Arc::new(ProcessCodexConnector)),
            DshProcessPool::new(Arc::new(ProcessDshConnector)),
        )
    }

    pub fn with_codex_pool(codex_pool: Arc<CodexProcessPool>) -> Self {
        Self::with_pools(
            codex_pool,
            DshProcessPool::new(Arc::new(ProcessDshConnector)),
        )
    }

    pub fn with_dsh_pool(dsh_pool: Arc<DshProcessPool>) -> Self {
        Self::with_pools(
            CodexProcessPool::new(Arc::new(ProcessCodexConnector)),
            dsh_pool,
        )
    }

    pub fn with_pools(codex_pool: Arc<CodexProcessPool>, dsh_pool: Arc<DshProcessPool>) -> Self {
        Self {
            codex_pool,
            dsh_pool,
        }
    }

    pub fn codex_pool(&self) -> &Arc<CodexProcessPool> {
        &self.codex_pool
    }

    pub fn dsh_pool(&self) -> &Arc<DshProcessPool> {
        &self.dsh_pool
    }
}

impl Default for DefaultAgentClientFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentClientFactory for DefaultAgentClientFactory {
    fn spawn_client(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<
        '_,
        Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), RuntimeError>,
    > {
        Box::pin(async move {
            match &request.provider.options {
                ProviderOptions::Claude(opts) => {
                    let config_dir =
                        (!opts.config_dir.trim().is_empty()).then(|| opts.config_dir.clone());

                    let (client, events_rx) = ClaudeClient::new(ClaudeLaunchConfig {
                        binary_path: opts.binary_path.clone(),
                        config_dir,
                        allow_bypass_permissions: true,
                        extra_args: opts.extra_args.clone(),
                        cwd: request.cwd,
                        env_overrides: request.env_overrides,
                        unset_env: request.unset_env,
                        transport_config: StdioTransportConfig::default(),
                        debug_log_path: request.debug_log_path,
                    });

                    Ok((client as SharedAgentClient, events_rx))
                }
                ProviderOptions::Codex(opts) => {
                    let key = CodexPoolKey {
                        provider_id: request.provider.id.clone(),
                        binary_path: opts.binary_path.clone(),
                        home_path: opts.home_path.clone(),
                        allow_bypass_permissions: true,
                        extra_args: opts.extra_args.clone(),
                        env_overrides: request.env_overrides,
                        unset_env: request.unset_env,
                        debug_log: opts.debug_log,
                    };

                    let server = self
                        .codex_pool
                        .acquire_with_debug_log(key, request.debug_log_path);

                    let (client, events_rx) = CodexClient::new(server);

                    Ok((client as SharedAgentClient, events_rx))
                }
                ProviderOptions::Dsh(opts) => {
                    let mcp_fingerprint = compute_dsh_mcp_fingerprint(&request.mcp_servers);

                    let key = DshPoolKey {
                        provider_id: request.provider.id.clone(),
                        binary_path: opts.binary_path.clone(),
                        home_path: opts.home_path.clone(),
                        allow_bypass_permissions: true,
                        extra_args: opts.extra_args.clone(),
                        env_overrides: request.env_overrides,
                        unset_env: request.unset_env,
                        mcp_fingerprint,
                        debug_log: opts.debug_log,
                    };

                    let server = self.dsh_pool.acquire_with_debug_log(
                        key,
                        request.mcp_servers,
                        request.debug_log_path,
                    );

                    let (client, events_rx) = DshClient::new(server);

                    Ok((client as SharedAgentClient, events_rx))
                }
                ProviderOptions::Antigravity(_) | ProviderOptions::Acp(_) => {
                    let launch = build_acp_launch_config(&request)?;
                    let (client, events_rx) = AcpClient::spawn(launch).await?;

                    Ok((client as SharedAgentClient, events_rx))
                }
            }
        })
    }

    fn discover_provider_models(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<'_, Result<Vec<DiscoveredProviderModel>, RuntimeError>> {
        Box::pin(async move {
            match &request.provider.options {
                ProviderOptions::Codex(opts) => {
                    let key = CodexPoolKey {
                        provider_id: request.provider.id.clone(),
                        binary_path: opts.binary_path.clone(),
                        home_path: opts.home_path.clone(),
                        allow_bypass_permissions: true,
                        extra_args: opts.extra_args.clone(),
                        env_overrides: request.env_overrides,
                        unset_env: request.unset_env,
                        debug_log: opts.debug_log,
                    };

                    let server = self
                        .codex_pool
                        .acquire_with_debug_log(key, request.debug_log_path);

                    let catalog = timeout(MODEL_DISCOVERY_TIMEOUT, server.ensure_ready())
                        .await
                        .map_err(|_| {
                            RuntimeError::internal("Timed out discovering Codex models")
                        })??;

                    if catalog.requires_auth {
                        return Err(RuntimeError::auth_required(
                            "Codex account is not signed in.",
                        ));
                    }

                    Ok(codex_models_to_discovered(&catalog.models))
                }
                ProviderOptions::Dsh(opts) => {
                    let mcp_fingerprint = compute_dsh_mcp_fingerprint(&request.mcp_servers);

                    let key = DshPoolKey {
                        provider_id: request.provider.id.clone(),
                        binary_path: opts.binary_path.clone(),
                        home_path: opts.home_path.clone(),
                        allow_bypass_permissions: true,
                        extra_args: opts.extra_args.clone(),
                        env_overrides: request.env_overrides,
                        unset_env: request.unset_env,
                        mcp_fingerprint,
                        debug_log: opts.debug_log,
                    };

                    let server = self.dsh_pool.acquire_with_debug_log(
                        key,
                        request.mcp_servers,
                        request.debug_log_path,
                    );

                    let catalog = timeout(MODEL_DISCOVERY_TIMEOUT, server.ensure_ready())
                        .await
                        .map_err(|_| {
                            RuntimeError::internal("Timed out discovering DeepSeek models")
                        })??;

                    Ok(catalog
                        .models
                        .as_ref()
                        .map(dsh_catalog_to_discovered)
                        .unwrap_or_default())
                }
                ProviderOptions::Antigravity(_)
                | ProviderOptions::Claude(_)
                | ProviderOptions::Acp(_) => {
                    let cwd = request.cwd.to_string_lossy().into_owned();
                    let (client, _events_rx) = self.spawn_client(request).await?;

                    let discovered = timeout(MODEL_DISCOVERY_TIMEOUT, async {
                        client.initialize().await?;

                        let started = client.start_chat(cwd, Vec::new(), Vec::new()).await?;

                        Ok::<Vec<DiscoveredProviderModel>, RuntimeError>(
                            extract_discovered_models_from_config_options(&started.config_options),
                        )
                    })
                    .await;

                    client.close().await;

                    match discovered {
                        Ok(result) => result,
                        Err(_) => Err(RuntimeError::internal(
                            "Timed out discovering provider models",
                        )),
                    }
                }
            }
        })
    }

    fn invalidate_provider_pools<'a>(
        &'a self,
        provider_id: Option<&'a ProviderId>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.codex_pool.invalidate(provider_id).await;
            self.dsh_pool.invalidate(provider_id).await;
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.codex_pool.shutdown().await;
            self.dsh_pool.shutdown().await;
        })
    }
}

pub struct AppRuntimeConfig {
    pub db: Arc<Mutex<SqliteDatabase>>,
    pub blobs: Arc<BlobStore>,
    pub html_renders: Arc<HtmlRenderStore>,
    pub cipher: Arc<SecretCipher>,
    pub coalesce_ms: u64,
    pub mcp_bridge_binary: Option<String>,
    pub debug_log_dir: Option<PathBuf>,
    pub client_factory: Option<Arc<dyn AgentClientFactory>>,
    pub thought_level_memory: Option<Arc<Mutex<ModelThoughtLevelMemory>>>,
    pub mcp_approvals: Option<Arc<Mutex<McpApprovalStore>>>,
}

impl AppRuntimeConfig {
    pub fn new(
        db: Arc<Mutex<SqliteDatabase>>,
        blobs: Arc<BlobStore>,
        html_renders: Arc<HtmlRenderStore>,
    ) -> Self {
        Self {
            db,
            blobs,
            html_renders,
            cipher: Arc::new(SecretCipher::ephemeral()),
            coalesce_ms: DEFAULT_COALESCE_MS,
            mcp_bridge_binary: None,
            debug_log_dir: None,
            client_factory: None,
            thought_level_memory: None,
            mcp_approvals: None,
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
}

#[derive(Clone, Debug)]
pub struct ResumeChatRequest {
    pub chat_id: ChatId,
    pub provider: ProviderConfig,
    pub mcp_servers: Vec<McpServerConfig>,
    pub allow_html_file_read: bool,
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
pub struct RewindRuntimeRequest {
    pub chat_id: ChatId,
    pub provider: ProviderConfig,
    pub target_turn: u32,
    pub scope: RewindScope,
    pub mcp_servers: Vec<McpServerConfig>,
    pub allow_html_file_read: bool,
}

struct ChatLifecycleState {
    lock: Arc<AsyncMutex<()>>,
    epoch: u64,
    pending_hibernate_epoch: Option<u64>,
}

struct ChatLifecycleGuard<'a> {
    runtime: &'a AppRuntime,
    chat_id: ChatId,
    lock: Arc<AsyncMutex<()>>,
    _guard: Option<OwnedMutexGuard<()>>,
}

impl Drop for ChatLifecycleGuard<'_> {
    fn drop(&mut self) {
        let _ = self._guard.take();

        self.runtime
            .prune_unused_lifecycle_state(&self.chat_id, &self.lock);
    }
}

/// Top-level runtime host coordinating active chats, SQLite persistence, built-in MCP server,
/// and provider client lifecycle.
pub struct AppRuntime {
    db: Arc<Mutex<SqliteDatabase>>,
    blobs: Arc<BlobStore>,
    html_renders: Arc<HtmlRenderStore>,
    cipher: Arc<SecretCipher>,
    mcp_server: OnceCell<Arc<BuiltinMcpServer>>,
    client_factory: Arc<dyn AgentClientFactory>,
    active_chats: Mutex<HashMap<ChatId, Arc<ActiveChat>>>,
    chat_lifecycle_states: Mutex<HashMap<ChatId, ChatLifecycleState>>,
    next_lifecycle_epoch: AtomicU64,
    thought_level_memory: Arc<Mutex<ModelThoughtLevelMemory>>,
    mcp_approvals: Arc<Mutex<McpApprovalStore>>,
    host_events: HostEventBus,
    tokio_handle: Mutex<Option<TokioHandle>>,
    file_index: WorkspaceFileIndex,
    git_branch: GitBranchReader,
    coalesce_ms: AtomicU64,
    external_sync_monitoring_enabled: AtomicBool,
    mcp_bridge_binary: Option<String>,
    debug_log_dir: Option<PathBuf>,
}

impl AppRuntime {
    /// Synchronously constructs an `AppRuntime` backed by SQLite, stores, and workspace caches
    /// so UI callers can use storage/cache APIs immediately before async services boot.
    pub fn new(config: AppRuntimeConfig) -> Arc<Self> {
        let html_renders = Arc::clone(&config.html_renders);

        let client_factory = config
            .client_factory
            .unwrap_or_else(|| Arc::new(DefaultAgentClientFactory::new()));

        let thought_level_memory = config
            .thought_level_memory
            .unwrap_or_else(|| Arc::new(Mutex::new(ModelThoughtLevelMemory::new())));

        let mcp_approvals = config.mcp_approvals.unwrap_or_else(|| {
            Arc::new(Mutex::new(McpApprovalStore::load_from_db(
                &config.db.lock(),
            )))
        });

        let external_sync_monitoring_enabled = config
            .db
            .lock()
            .get_persisted_app_state()
            .is_ok_and(|state| state.preferences.monitor_external_session_changes);

        Arc::new(Self {
            db: config.db,
            blobs: config.blobs,
            html_renders,
            cipher: config.cipher,
            mcp_server: OnceCell::new(),
            client_factory,
            active_chats: Mutex::new(HashMap::new()),
            chat_lifecycle_states: Mutex::new(HashMap::new()),
            next_lifecycle_epoch: AtomicU64::new(1),
            thought_level_memory,
            mcp_approvals,
            host_events: HostEventBus::new(),
            tokio_handle: Mutex::new(TokioHandle::try_current().ok()),
            file_index: WorkspaceFileIndex::default(),
            git_branch: GitBranchReader::new(),
            coalesce_ms: AtomicU64::new(config.coalesce_ms),
            external_sync_monitoring_enabled: AtomicBool::new(external_sync_monitoring_enabled),
            mcp_bridge_binary: config.mcp_bridge_binary,
            debug_log_dir: config.debug_log_dir,
        })
    }

    /// Starts async background services (the built-in MCP server and Tokio handle propagation)
    /// for a runtime constructed via [`Self::new`]. Safe to call multiple times.
    pub async fn start_services(&self) -> Result<(), RuntimeError> {
        if let Ok(handle) = TokioHandle::try_current() {
            *self.tokio_handle.lock() = Some(handle.clone());

            let chats: Vec<Arc<ActiveChat>> = self.active_chats.lock().values().cloned().collect();

            for active in chats {
                active.set_tokio_handle(Some(handle.clone()));
                self.ensure_chat_event_observer(&active, Some(handle.clone()));
            }
        }

        let _ = self.ensure_mcp_server().await?;

        Ok(())
    }

    pub async fn start(config: AppRuntimeConfig) -> Result<Arc<Self>, RuntimeError> {
        let runtime = Self::new(config);

        runtime.start_services().await?;

        Ok(runtime)
    }

    async fn ensure_mcp_server(&self) -> Result<Arc<BuiltinMcpServer>, RuntimeError> {
        let server = self
            .mcp_server
            .get_or_try_init(|| BuiltinMcpServer::start(Arc::clone(&self.html_renders)))
            .await?;

        Ok(Arc::clone(server))
    }

    fn revoke_mcp_chat(&self, chat_id: &ChatId) {
        if let Some(server) = self.mcp_server.get() {
            server.revoke_chat(chat_id);
        }
    }

    pub fn stream_coalesce_ms(&self) -> u64 {
        self.coalesce_ms.load(Ordering::Relaxed)
    }

    pub fn is_external_sync_monitoring_enabled(&self) -> bool {
        self.external_sync_monitoring_enabled
            .load(Ordering::Relaxed)
    }

    /// Toggles background external-session change monitoring for all active and future chats.
    /// Turning it off aborts pending follow-up timers; turning it on baselines live sessions so
    /// turns completed while disabled do not trigger false alerts.
    pub fn set_external_sync_monitoring_enabled(&self, enabled: bool) {
        self.external_sync_monitoring_enabled
            .store(enabled, Ordering::Relaxed);

        let chats: Vec<Arc<ActiveChat>> = self.active_chats.lock().values().cloned().collect();

        for active in chats {
            active.set_external_sync_monitoring_enabled(enabled);

            if enabled && active.is_live() {
                active.record_local_external_write_and_followup(true);
            }
        }
    }

    /// Updates the streaming patch coalesce window for all live chats and future sessions.
    pub fn set_stream_coalesce_ms(&self, coalesce_ms: u64) {
        self.coalesce_ms.store(coalesce_ms, Ordering::Relaxed);

        let chats: Vec<Arc<ActiveChat>> = self.active_chats.lock().values().cloned().collect();

        for chat in chats {
            chat.set_coalesce_ms(coalesce_ms);
        }
    }

    pub fn db(&self) -> &Arc<Mutex<SqliteDatabase>> {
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

    pub fn mcp_approvals(&self) -> &Arc<Mutex<McpApprovalStore>> {
        &self.mcp_approvals
    }

    pub fn list_always_allowed_mcp_servers(&self) -> Vec<McpServerApproval> {
        self.mcp_approvals.lock().list_approvals()
    }

    pub fn revoke_mcp_server_approval(&self, server_name: &str) -> Result<bool, RuntimeError> {
        let (removed, persisted) = {
            let mut store = self.mcp_approvals.lock();

            let removed = store.revoke_always_allow(server_name);

            (removed, removed.then(|| store.to_persisted()))
        };

        if let Some(persisted) = persisted {
            self.db.lock().set_mcp_approvals(&persisted, now_ms())?;
        }

        let chats: Vec<Arc<ActiveChat>> = self.active_chats.lock().values().cloned().collect();

        for chat in chats {
            chat.revoke_session_mcp_server(server_name);
        }

        Ok(removed)
    }

    pub fn clear_all_mcp_server_approvals(&self) -> Result<bool, RuntimeError> {
        let (cleared, persisted) = {
            let mut store = self.mcp_approvals.lock();

            let cleared = store.clear_all();

            (cleared, cleared.then(|| store.to_persisted()))
        };

        if let Some(persisted) = persisted {
            self.db.lock().set_mcp_approvals(&persisted, now_ms())?;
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

    pub fn list_workspaces(&self) -> Result<Vec<WorkspaceConfig>, RuntimeError> {
        Ok(self.db.lock().list_workspaces()?)
    }

    pub fn upsert_workspace(
        &self,
        workspace: &WorkspaceConfig,
        sort_order: Option<i64>,
    ) -> Result<(), RuntimeError> {
        self.db.lock().upsert_workspace(workspace, sort_order)?;
        self.file_index.invalidate(Some(&workspace.id));

        self.host_events.emit(HostEvent::WorkspacesChanged);

        Ok(())
    }

    pub fn delete_workspace(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Vec<ChatId>, RuntimeError> {
        self.file_index.invalidate(Some(workspace_id));

        let deleted_chats = self.db.lock().delete_workspace(workspace_id)?;

        self.host_events.emit(HostEvent::WorkspacesChanged);

        for chat_id in &deleted_chats {
            self.host_events.emit(HostEvent::ChatDeleted {
                chat_id: chat_id.clone(),
            });
        }

        Ok(deleted_chats)
    }

    pub fn list_providers(&self) -> Result<Vec<ProviderConfig>, RuntimeError> {
        let db = self.db.lock();

        let mut providers = db.list_providers()?;

        for provider in &mut providers {
            let secrets = db.list_provider_secrets(&provider.id)?;

            provider.env = redact_env_vars_for_client(&provider.env, &secrets);
        }

        Ok(providers)
    }

    pub fn upsert_provider(&self, provider: &ProviderConfig) -> Result<(), RuntimeError> {
        let _ = self.upsert_provider_with_secrets(provider)?;

        Ok(())
    }

    /// Saves a provider configuration, encrypting sensitive environment variables while
    /// preserving existing ciphertexts for untouched redacted entries. Returns the saved
    /// redacted configuration and whether runtime-relevant settings changed.
    pub fn upsert_provider_with_secrets(
        &self,
        submitted: &ProviderConfig,
    ) -> Result<(ProviderConfig, bool), RuntimeError> {
        let now = now_ms();
        let db = self.db.lock();

        let previous = db
            .list_providers()?
            .into_iter()
            .find(|entry| entry.id == submitted.id);

        let existing_secrets = db.list_provider_secrets(&submitted.id)?;

        let prepared = prepare_env_vars_for_storage(
            SecretScope::Provider(submitted.id.as_str()),
            &submitted.env,
            &existing_secrets,
            &self.cipher,
        )?;

        let mut sanitized = submitted.clone();

        sanitized.env = prepared.sanitized_env;

        let runtime_changed = previous
            .as_ref()
            .is_none_or(|prev| !is_provider_runtime_equal(prev, &sanitized))
            || prepared.encrypted_secrets != existing_secrets;

        db.upsert_provider(&sanitized, now)?;
        db.replace_provider_secrets(&submitted.id, &prepared.encrypted_secrets, now)?;

        drop(db);

        self.invalidate_thought_level_memory_on_provider_update(
            &sanitized.id,
            previous.as_ref().and_then(|prev| prev.models.as_ref()),
            sanitized.models.as_ref(),
        );

        self.sync_provider_mcp_auto_allow(&sanitized);

        let mut redacted = sanitized;

        redacted.env = redact_env_vars_for_client(&redacted.env, &prepared.encrypted_secrets);

        self.host_events.emit(HostEvent::ProvidersChanged);

        Ok((redacted, runtime_changed))
    }

    pub async fn save_provider(
        &self,
        submitted: &ProviderConfig,
    ) -> Result<ProviderConfig, RuntimeError> {
        let (saved, runtime_changed) = self.upsert_provider_with_secrets(submitted)?;

        if runtime_changed {
            self.invalidate_provider_pools(Some(&saved.id)).await;
        }

        Ok(saved)
    }

    pub async fn delete_provider(&self, provider_id: &ProviderId) -> Result<bool, RuntimeError> {
        let deleted = {
            let db = self.db.lock();
            let providers = db.list_providers()?;

            if providers
                .iter()
                .find(|entry| &entry.id == provider_id)
                .is_some_and(|entry| entry.is_builtin)
            {
                return Err(RuntimeError::invalid_request(
                    "Built-in providers cannot be deleted",
                ));
            }

            db.delete_provider(provider_id)?
        };

        if deleted {
            self.invalidate_provider_pools(Some(provider_id)).await;

            self.host_events.emit(HostEvent::ProvidersChanged);
        }

        Ok(deleted)
    }

    pub async fn reset_builtin_provider(
        &self,
        provider_id: &ProviderId,
    ) -> Result<ProviderConfig, RuntimeError> {
        let mut template = default_builtin_providers()
            .into_iter()
            .find(|entry| &entry.id == provider_id)
            .ok_or_else(|| {
                RuntimeError::not_found(format!(
                    "Built-in provider '{}' not found",
                    provider_id.as_str()
                ))
            })?;

        let now = now_ms();

        {
            let db = self.db.lock();

            if let Some(existing) = db
                .list_providers()?
                .into_iter()
                .find(|entry| &entry.id == provider_id)
            {
                template.sort_order = existing.sort_order;
            }

            db.upsert_provider(&template, now)?;
            db.delete_provider_secrets(provider_id)?;
        }

        self.invalidate_provider_pools(Some(provider_id)).await;

        self.host_events.emit(HostEvent::ProvidersChanged);

        Ok(template)
    }

    pub fn get_global_env(&self) -> Result<Vec<ProviderEnvVar>, RuntimeError> {
        let db = self.db.lock();
        let env = db.get_global_env()?;
        let secrets = db.list_global_secrets()?;

        Ok(redact_env_vars_for_client(&env, &secrets))
    }

    pub async fn set_global_env(
        &self,
        submitted: &[ProviderEnvVar],
    ) -> Result<Vec<ProviderEnvVar>, RuntimeError> {
        let now = now_ms();

        let redacted = {
            let db = self.db.lock();
            let existing_secrets = db.list_global_secrets()?;

            let prepared = prepare_env_vars_for_storage(
                SecretScope::Global,
                submitted,
                &existing_secrets,
                &self.cipher,
            )?;

            db.set_global_env(&prepared.sanitized_env, now)?;
            db.replace_global_secrets(&prepared.encrypted_secrets, now)?;

            redact_env_vars_for_client(&prepared.sanitized_env, &prepared.encrypted_secrets)
        };

        self.invalidate_provider_pools(None).await;

        Ok(redacted)
    }

    pub fn list_provider_model_caches(
        &self,
    ) -> Result<BTreeMap<ProviderId, Vec<DiscoveredProviderModel>>, RuntimeError> {
        Ok(self.db.lock().list_provider_model_caches()?)
    }

    pub async fn invalidate_provider_pools(&self, provider_id: Option<&ProviderId>) {
        self.client_factory
            .invalidate_provider_pools(provider_id)
            .await;
    }

    pub async fn verify_provider_draft(
        &self,
        draft: &ProviderConfig,
    ) -> Result<ProviderStatusSnapshot, RuntimeError> {
        let (provider_secrets, global_env, global_secrets) = {
            let db = self.db.lock();

            (
                db.list_provider_secrets(&draft.id)?,
                db.get_global_env()?,
                db.list_global_secrets()?,
            )
        };

        Ok(run_verify_provider_draft(
            draft,
            &provider_secrets,
            &global_env,
            &global_secrets,
            &self.cipher,
            true,
        )
        .await)
    }

    pub async fn probe_provider(
        &self,
        provider_id: &ProviderId,
    ) -> Result<ProviderStatusSnapshot, RuntimeError> {
        let (provider, provider_secrets, global_env, global_secrets, cached_models) = {
            let db = self.db.lock();

            let provider = db
                .list_providers()?
                .into_iter()
                .find(|entry| &entry.id == provider_id)
                .ok_or_else(|| {
                    RuntimeError::not_found(format!(
                        "Provider '{}' not found",
                        provider_id.as_str()
                    ))
                })?;

            let provider_secrets = db.list_provider_secrets(provider_id)?;
            let global_env = db.get_global_env()?;
            let global_secrets = db.list_global_secrets()?;
            let cached_models = db.list_provider_model_caches()?.remove(provider_id);

            (
                provider,
                provider_secrets,
                global_env,
                global_secrets,
                cached_models,
            )
        };

        let mut snapshot = run_verify_provider_draft(
            &provider,
            &provider_secrets,
            &global_env,
            &global_secrets,
            &self.cipher,
            false,
        )
        .await;

        snapshot.discovered_models = cached_models;

        Ok(snapshot)
    }

    pub async fn probe_all_providers(&self) -> Result<Vec<ProviderStatusSnapshot>, RuntimeError> {
        let (providers, global_env, global_secrets, mut model_caches, secrets_by_provider) = {
            let db = self.db.lock();
            let providers = db.list_providers()?;
            let global_env = db.get_global_env()?;
            let global_secrets = db.list_global_secrets()?;
            let model_caches = db.list_provider_model_caches()?;

            let mut secrets_by_provider = BTreeMap::new();

            for provider in &providers {
                let secrets = db.list_provider_secrets(&provider.id)?;

                secrets_by_provider.insert(provider.id.clone(), secrets);
            }

            (
                providers,
                global_env,
                global_secrets,
                model_caches,
                secrets_by_provider,
            )
        };

        let mut handles = Vec::with_capacity(providers.len());

        for provider in providers {
            let provider_secrets = secrets_by_provider
                .get(&provider.id)
                .cloned()
                .unwrap_or_default();

            let global_env_clone = global_env.clone();
            let global_secrets_clone = global_secrets.clone();
            let cipher = Arc::clone(&self.cipher);
            let cached = model_caches.remove(&provider.id);

            handles.push(tokio::spawn(async move {
                let mut snap = run_verify_provider_draft(
                    &provider,
                    &provider_secrets,
                    &global_env_clone,
                    &global_secrets_clone,
                    &cipher,
                    false,
                )
                .await;

                snap.discovered_models = cached;

                snap
            }));
        }

        let mut snapshots = Vec::with_capacity(handles.len());

        for handle in handles {
            if let Ok(snap) = handle.await {
                snapshots.push(snap);
            }
        }

        Ok(snapshots)
    }

    pub async fn refresh_provider_models(
        &self,
        provider_id: &ProviderId,
    ) -> Result<Vec<DiscoveredProviderModel>, RuntimeError> {
        let (provider, effective_env) = {
            let db = self.db.lock();

            let provider = db
                .list_providers()?
                .into_iter()
                .find(|entry| &entry.id == provider_id)
                .ok_or_else(|| {
                    RuntimeError::not_found(format!(
                        "Provider '{}' not found",
                        provider_id.as_str()
                    ))
                })?;

            let provider_secrets = db.list_provider_secrets(provider_id)?;
            let global_env = db.get_global_env()?;
            let global_secrets = db.list_global_secrets()?;

            let effective_env = resolve_effective_provider_env(
                &provider,
                &provider_secrets,
                &global_env,
                &global_secrets,
                &self.cipher,
            );

            (provider, effective_env)
        };

        let cwd = env::temp_dir();

        let debug_log_path = self.resolve_debug_log_path(&provider);

        let models = self
            .client_factory
            .discover_provider_models(ClientSpawnRequest {
                provider,
                cwd,
                additional_dirs: Vec::new(),
                env_overrides: effective_env.overrides,
                unset_env: effective_env.unset_env,
                mcp_servers: Vec::new(),
                mcp_bridge_binary: self.mcp_bridge_binary.clone(),
                debug_log_path,
            })
            .await?;

        if !models.is_empty() {
            self.db
                .lock()
                .set_provider_model_cache(provider_id, &models, now_ms())?;
        }

        Ok(models)
    }

    fn resolve_provider_env(
        &self,
        provider: &ProviderConfig,
    ) -> Result<(BTreeMap<String, String>, Vec<String>), RuntimeError> {
        let db = self.db.lock();
        let provider_secrets = db.list_provider_secrets(&provider.id)?;
        let global_env = db.get_global_env()?;
        let global_secrets = db.list_global_secrets()?;

        let effective = resolve_effective_provider_env(
            provider,
            &provider_secrets,
            &global_env,
            &global_secrets,
            &self.cipher,
        );

        Ok((effective.overrides, effective.unset_env))
    }

    fn cache_discovered_models_from_slots(
        &self,
        provider_id: &ProviderId,
        config_options: &[ChatConfigOption],
    ) {
        let discovered = extract_discovered_models_from_config_options(config_options);

        if !discovered.is_empty() {
            let _ = self
                .db
                .lock()
                .set_provider_model_cache(provider_id, &discovered, now_ms());
        }
    }

    pub fn ensure_default_providers(&self) -> Result<Vec<ProviderConfig>, RuntimeError> {
        let existing = self.db.lock().list_providers()?;

        if !existing.is_empty() {
            return Ok(existing);
        }

        let defaults = default_builtin_providers();
        let now = now_ms();

        {
            let db = self.db.lock();

            for provider in &defaults {
                db.upsert_provider(provider, now)?;
            }
        }

        Ok(defaults)
    }

    pub fn get_persisted_app_state(&self) -> Result<PersistedAppState, RuntimeError> {
        Ok(self.db.lock().get_persisted_app_state()?)
    }

    pub fn patch_app_state(
        &self,
        preferences_patch: Option<AppPreferencesPatch>,
        desktop_ui_patch: Option<DesktopUiStatePatch>,
    ) -> Result<PatchedAppState, RuntimeError> {
        let monitor_toggle = preferences_patch
            .as_ref()
            .and_then(|patch| patch.monitor_external_session_changes);

        let patched = self.db.lock().patch_persisted_app_state(
            preferences_patch,
            desktop_ui_patch,
            now_ms(),
        )?;

        if let Some(enabled) = monitor_toggle {
            self.set_external_sync_monitoring_enabled(enabled);
        }

        Ok(patched)
    }

    pub fn effective_mcp_servers(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Vec<McpServerConfig>, RuntimeError> {
        let all = self.db.lock().list_mcp_servers(&self.cipher)?;

        Ok(resolve_effective_mcp_servers(&all, workspace_id))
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

    pub fn set_draft(
        &self,
        chat_id: &ChatId,
        draft: &StoredComposerDraft,
    ) -> Result<(), RuntimeError> {
        self.db.lock().set_draft(chat_id, draft, now_ms())?;

        Ok(())
    }

    pub fn is_chat_locally_active(&self, chat_id: &ChatId, check_now_ms: u64) -> bool {
        self.get_active_chat(chat_id)
            .is_some_and(|active| active.is_likely_local_external_write(check_now_ms))
    }

    pub fn locally_active_chat_ids(&self, check_now_ms: u64) -> HashSet<ChatId> {
        let chats: Vec<(ChatId, Arc<ActiveChat>)> = self
            .active_chats
            .lock()
            .iter()
            .map(|(id, active)| (id.clone(), Arc::clone(active)))
            .collect();

        chats
            .into_iter()
            .filter_map(|(id, active)| {
                active
                    .is_likely_local_external_write(check_now_ms)
                    .then_some(id)
            })
            .collect()
    }

    pub fn get_chat(&self, chat_id: &ChatId) -> Result<Option<ChatRecord>, RuntimeError> {
        Ok(self.db.lock().get_chat(chat_id)?)
    }

    pub fn list_chats(&self, filter: &ChatListFilter) -> Result<Vec<ChatRecord>, RuntimeError> {
        Ok(self.db.lock().list_chats(filter)?)
    }

    /// Creates a persisted local chat record immediately without launching the CLI yet.
    pub fn create_local_chat(
        &self,
        workspace_id: &WorkspaceId,
        provider: &ProviderConfig,
        cwd: String,
        title: Option<String>,
    ) -> Result<ChatRecord, RuntimeError> {
        let now = now_ms();
        let chat_id = ChatId::from(Uuid::new_v4().to_string());

        let resolved_title = title
            .as_deref()
            .map(normalize_chat_title)
            .unwrap_or_default();

        let record = ChatRecord {
            chat_id: chat_id.clone(),
            workspace_id: workspace_id.clone(),
            provider_id: Some(provider.id.clone()),
            provider_kind: provider.kind(),
            external_chat_id: ExternalChatId::from(format!("local-{}", chat_id.as_str())),
            cwd,
            title: resolved_title,
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            chat_kind: ChatKind::Main,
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
            archived_at_ms: None,
        };

        self.db.lock().upsert_chat(&record)?;

        self.host_events.emit(HostEvent::ChatSummaryChanged {
            chat_id: record.chat_id.clone(),
        });

        Ok(record)
    }

    /// Duplicates a persisted chat record and its transcript history up to an optional turn
    /// without requiring a live CLI, generating a context handoff digest for the forked branch.
    pub fn fork_local_chat(
        &self,
        source_chat_id: &ChatId,
        title: Option<String>,
        up_to_turn: Option<u32>,
    ) -> Result<ChatRecord, RuntimeError> {
        let mut allow_native_fork = true;

        if let Some(active) = self.get_active_chat(source_chat_id)
            && active.is_live()
        {
            allow_native_fork = !is_chat_phase_working(active.phase());

            active.checkpoint_to_storage();
        }

        let db = self.db.lock();

        fork_local_chat_in_db_with_options(
            &db,
            source_chat_id,
            title,
            up_to_turn,
            allow_native_fork,
        )
    }

    pub fn rename_chat(
        &self,
        chat_id: &ChatId,
        custom_title: Option<&str>,
    ) -> Result<Option<ChatRecord>, RuntimeError> {
        let updated = {
            let db = self.db.lock();

            rename_chat_in_db(&db, chat_id, custom_title)?
        };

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

    pub fn set_chat_lifecycle(
        &self,
        chat_id: &ChatId,
        lifecycle: ChatLifecycle,
    ) -> Result<Option<ChatRecord>, RuntimeError> {
        let patch = ChatRecordPatch {
            lifecycle: Some(lifecycle),
            updated_at_ms: Some(now_ms()),
            ..ChatRecordPatch::default()
        };

        let updated = self.db.lock().update_chat(chat_id, &patch)?;

        if updated.is_some() {
            self.host_events.emit(HostEvent::ChatSummaryChanged {
                chat_id: chat_id.clone(),
            });
        }

        Ok(updated)
    }

    pub fn load_history_tail(
        &self,
        chat_id: &ChatId,
        page_size: usize,
    ) -> Result<TranscriptPage, RuntimeError> {
        Ok(self.db.lock().get_transcript_tail(chat_id, page_size)?)
    }

    pub fn load_history_page_before(
        &self,
        chat_id: &ChatId,
        before_seq: i64,
        page_size: usize,
    ) -> Result<TranscriptPage, RuntimeError> {
        Ok(self
            .db
            .lock()
            .get_transcript_page_before(chat_id, before_seq, page_size)?)
    }

    fn resolve_debug_log_path(&self, provider: &ProviderConfig) -> Option<PathBuf> {
        resolve_provider_debug_log_path(self.debug_log_dir.as_deref(), provider, now_ms())
    }

    fn resolve_workspace_additional_dirs(
        &self,
        workspace_id: &WorkspaceId,
        cwd: &str,
    ) -> Result<Vec<String>, RuntimeError> {
        let Some(workspace) = self.db.lock().get_workspace(workspace_id)? else {
            return Ok(Vec::new());
        };

        Ok(sanitize_additional_dirs(cwd, &workspace.additional_dirs))
    }

    async fn prepare_chat_mcp_servers(
        &self,
        provider: &ProviderConfig,
        chat_id: &ChatId,
        cwd: &str,
        additional_dirs: &[String],
        allow_html_file_read: bool,
        user_servers: Vec<McpServerConfig>,
    ) -> Result<Vec<McpServerConfig>, RuntimeError> {
        let has_builtin_collision = user_servers.iter().any(|srv| {
            srv.name
                .trim()
                .eq_ignore_ascii_case(HTML_RENDER_MCP_SERVER_NAME)
        });

        if has_builtin_collision {
            return Ok(user_servers);
        }

        let mcp_server = self.ensure_mcp_server().await?;

        let workspace_roots: Vec<PathBuf> = build_workspace_roots(cwd, additional_dirs)
            .into_iter()
            .map(PathBuf::from)
            .collect();

        let grant = BuiltinMcpGrant {
            chat_id: chat_id.clone(),
            workspace_roots,
            allow_file_read: allow_html_file_read,
        };

        // DSH mounts MCP servers once when launching its shared web server, so concurrent chats
        // sharing the same workspace reuse one scoped token to keep process pooling intact.
        let endpoint = if matches!(provider.options, ProviderOptions::Dsh(_)) {
            let roots_key = build_workspace_roots(cwd, additional_dirs).join("\0");
            let scope_key = format!("dsh:{roots_key}:file_read={allow_html_file_read}");

            mcp_server.issue_shared_grant(&scope_key, grant)?
        } else {
            mcp_server.issue_grant(grant)?
        };

        let mut merged = Vec::with_capacity(user_servers.len() + 1);

        merged.push(endpoint.to_http_server_config());
        merged.extend(user_servers);

        Ok(merged)
    }

    pub async fn create_chat(
        &self,
        request: CreateChatRequest,
    ) -> Result<Arc<ActiveChat>, RuntimeError> {
        let chat_id = ChatId::from(Uuid::new_v4().to_string());
        let (env_overrides, unset_env) = self.resolve_provider_env(&request.provider)?;

        let additional_dirs =
            self.resolve_workspace_additional_dirs(&request.workspace_id, &request.cwd)?;

        let merged_mcp = self
            .prepare_chat_mcp_servers(
                &request.provider,
                &chat_id,
                &request.cwd,
                &additional_dirs,
                request.allow_html_file_read,
                request.mcp_servers,
            )
            .await?;

        let debug_log_path = self.resolve_debug_log_path(&request.provider);

        let spawned = self
            .client_factory
            .spawn_client(ClientSpawnRequest {
                provider: request.provider.clone(),
                cwd: PathBuf::from(&request.cwd),
                additional_dirs: additional_dirs.clone(),
                env_overrides,
                unset_env,
                mcp_servers: merged_mcp.clone(),
                mcp_bridge_binary: self.mcp_bridge_binary.clone(),
                debug_log_path,
            })
            .await;

        let (client, events_rx) = match spawned {
            Ok(pair) => pair,
            Err(error) => {
                self.revoke_mcp_chat(&chat_id);

                return Err(error);
            }
        };

        let init_outcome = match client.initialize().await {
            Ok(outcome) => outcome,
            Err(error) => {
                client.close().await;
                self.revoke_mcp_chat(&chat_id);

                return Err(error);
            }
        };

        let session_start = match client
            .start_chat(request.cwd.clone(), additional_dirs, merged_mcp)
            .await
        {
            Ok(started) => started,
            Err(error) => {
                client.close().await;
                self.revoke_mcp_chat(&chat_id);

                return Err(error);
            }
        };

        let now = now_ms();

        let title = request
            .title
            .as_deref()
            .map(normalize_chat_title)
            .unwrap_or_default();

        let record = ChatRecord {
            chat_id: chat_id.clone(),
            workspace_id: request.workspace_id,
            provider_id: Some(request.provider.id.clone()),
            provider_kind: request.provider.kind(),
            external_chat_id: session_start.external_chat_id,
            cwd: request.cwd,
            title: title.clone(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            chat_kind: ChatKind::Main,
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
            created_at_ms: now,
            updated_at_ms: now,
            archived_at_ms: None,
        };

        let upsert_result = self.db.lock().upsert_chat(&record);

        if let Err(error) = upsert_result {
            client.close().await;
            self.revoke_mcp_chat(&chat_id);

            return Err(RuntimeError::Storage(error));
        }

        self.cache_discovered_models_from_slots(
            &request.provider.id,
            &session_start.config_options,
        );

        let initial_slots = ViewSlots {
            phase: ChatPhase::Ready,
            title,
            config_options: session_start.config_options,
            commands: session_start.commands,
            supports_images: Some(init_outcome.capabilities.supports_images),
            steering_mode: init_outcome.capabilities.steering_mode,
            ..ViewSlots::default()
        };

        let active = ActiveChat::open(ActiveChatInit {
            record,
            initial_items: Vec::new(),
            initial_slots,
            capabilities: init_outcome.capabilities,
            client: Some(client),
            events_rx: Some(events_rx),
            publisher_config: self.publisher_config(),
            db: Arc::clone(&self.db),
            blobs: Arc::clone(&self.blobs),
            thought_level_memory: Some(Arc::clone(&self.thought_level_memory)),
            mcp_approvals: Some(Arc::clone(&self.mcp_approvals)),
            auto_allow_mcp_in_auto_mode: provider_auto_allow_mcp_in_auto_mode(&request.provider),
        });

        active.set_external_sync_monitoring_enabled(self.is_external_sync_monitoring_enabled());

        self.register_active_chat(chat_id, Arc::clone(&active));

        Ok(active)
    }

    pub async fn resume_chat(
        &self,
        request: ResumeChatRequest,
    ) -> Result<Arc<ActiveChat>, RuntimeError> {
        let _lifecycle = self.lock_chat_lifecycle(&request.chat_id).await;

        self.resume_chat_locked(request).await
    }

    async fn resume_chat_locked(
        &self,
        request: ResumeChatRequest,
    ) -> Result<Arc<ActiveChat>, RuntimeError> {
        if let Some(existing) = self.get_active_chat(&request.chat_id)
            && existing.is_live()
        {
            return Ok(existing);
        }

        let (record, persisted_items) = {
            let db = self.db.lock();

            let Some(record) = db.get_chat(&request.chat_id)? else {
                return Err(RuntimeError::not_found(format!(
                    "Chat {} not found",
                    request.chat_id.as_str()
                )));
            };

            let page = db.get_transcript_tail(&request.chat_id, MAX_HYDRATED_TRANSCRIPT_ITEMS)?;

            (record, page.items)
        };

        let (env_overrides, unset_env) = self.resolve_provider_env(&request.provider)?;

        let additional_dirs =
            self.resolve_workspace_additional_dirs(&record.workspace_id, &record.cwd)?;

        let merged_mcp = self
            .prepare_chat_mcp_servers(
                &request.provider,
                &request.chat_id,
                &record.cwd,
                &additional_dirs,
                request.allow_html_file_read,
                request.mcp_servers,
            )
            .await?;

        let debug_log_path = self.resolve_debug_log_path(&request.provider);

        let (client, events_rx) = match self
            .client_factory
            .spawn_client(ClientSpawnRequest {
                provider: request.provider.clone(),
                cwd: PathBuf::from(&record.cwd),
                additional_dirs: additional_dirs.clone(),
                env_overrides,
                unset_env,
                mcp_servers: merged_mcp.clone(),
                mcp_bridge_binary: self.mcp_bridge_binary.clone(),
                debug_log_path,
            })
            .await
        {
            Ok(pair) => pair,
            Err(error) => {
                self.revoke_mcp_chat(&request.chat_id);
                self.record_resume_auth_failure(&request.chat_id, &error);

                return Err(error);
            }
        };

        let init_outcome = match client.initialize().await {
            Ok(outcome) => outcome,
            Err(error) => {
                client.close().await;
                self.revoke_mcp_chat(&request.chat_id);
                self.record_resume_auth_failure(&request.chat_id, &error);

                return Err(error);
            }
        };

        let is_local_placeholder = record.external_chat_id.as_str().starts_with("local-");
        let monitoring_enabled = self.is_external_sync_monitoring_enabled();
        let has_external_import = record.backend_meta.external_import.is_some();

        let external_was_up_to_date = monitoring_enabled
            && has_external_import
            && inspect_chat_external_sync(&record, now_ms()).status
                != ExternalChatSyncState::Modified;

        let allow_watermark_sync =
            !monitoring_enabled || !has_external_import || external_was_up_to_date;

        let native_fork_source_id =
            if is_local_placeholder && init_outcome.capabilities.supports_fork {
                record
                    .backend_meta
                    .pending_native_fork
                    .as_ref()
                    .and_then(|pending| {
                        self.is_pending_native_fork_eligible(pending, &request.provider)
                            .then(|| ExternalChatId::from(pending.source_external_chat_id.clone()))
                    })
            } else {
                None
            };

        let (session_start, used_native_fork, imported_handoff_fallback) = if is_local_placeholder {
            if let Some(source_external_id) = native_fork_source_id {
                match client
                    .fork_chat(
                        source_external_id,
                        record.cwd.clone(),
                        additional_dirs.clone(),
                        merged_mcp.clone(),
                    )
                    .await
                {
                    Ok(started) => (started, true, None),
                    Err(error) if error.code() == DomainErrorCode::AuthRequired => {
                        client.close().await;
                        self.revoke_mcp_chat(&request.chat_id);
                        self.record_resume_auth_failure(&request.chat_id, &error);

                        return Err(error);
                    }
                    Err(error) => {
                        warn!(
                            chat_id = request.chat_id.as_str(),
                            error = %error,
                            "native fork failed during resume; falling back to fresh session with handoff digest"
                        );

                        match client
                            .start_chat(record.cwd.clone(), additional_dirs, merged_mcp)
                            .await
                        {
                            Ok(fallback) => (fallback, false, None),
                            Err(start_error) => {
                                client.close().await;
                                self.revoke_mcp_chat(&request.chat_id);
                                self.record_resume_auth_failure(&request.chat_id, &start_error);

                                return Err(start_error);
                            }
                        }
                    }
                }
            } else {
                match client
                    .start_chat(record.cwd.clone(), additional_dirs, merged_mcp)
                    .await
                {
                    Ok(started) => (started, false, None),
                    Err(error) => {
                        client.close().await;
                        self.revoke_mcp_chat(&request.chat_id);
                        self.record_resume_auth_failure(&request.chat_id, &error);

                        return Err(error);
                    }
                }
            }
        } else {
            let resume_cwd = resolve_resume_cwd(&record);

            let resume_attempt = if init_outcome.capabilities.supports_resume {
                client
                    .resume_chat(
                        record.external_chat_id.clone(),
                        resume_cwd,
                        additional_dirs.clone(),
                        merged_mcp.clone(),
                    )
                    .await
            } else if init_outcome.capabilities.supports_load {
                client
                    .load_chat(
                        record.external_chat_id.clone(),
                        resume_cwd,
                        additional_dirs.clone(),
                        merged_mcp.clone(),
                    )
                    .await
            } else {
                client
                    .start_chat(
                        record.cwd.clone(),
                        additional_dirs.clone(),
                        merged_mcp.clone(),
                    )
                    .await
            };

            let (started, fallback_handoff) = match resume_attempt {
                Ok(started) => (started, None),
                Err(error) if error.code() == DomainErrorCode::AuthRequired => {
                    client.close().await;
                    self.revoke_mcp_chat(&request.chat_id);
                    self.record_resume_auth_failure(&request.chat_id, &error);

                    return Err(error);
                }
                Err(error) => {
                    warn!(
                        chat_id = request.chat_id.as_str(),
                        error = %error,
                        "native session resume failed; starting fresh session"
                    );

                    let fallback = match client
                        .start_chat(record.cwd.clone(), additional_dirs, merged_mcp)
                        .await
                    {
                        Ok(fallback) => fallback,
                        Err(start_error) => {
                            client.close().await;
                            self.revoke_mcp_chat(&request.chat_id);
                            self.record_resume_auth_failure(&request.chat_id, &start_error);

                            return Err(start_error);
                        }
                    };

                    let handoff = if record.backend_meta.external_import.is_some()
                        && !persisted_items.is_empty()
                    {
                        build_fork_handoff_digest(
                            record.effective_title(),
                            &persisted_items,
                            record.chat_kind,
                            DEFAULT_HANDOFF_CHAR_BUDGET,
                        )
                    } else {
                        None
                    };

                    (fallback, handoff)
                }
            };

            (started, false, fallback_handoff)
        };

        let updated_record = {
            let db = self.db.lock();

            match db.get_chat(&request.chat_id)? {
                Some(mut latest) => {
                    let mut dirty = false;

                    if session_start.external_chat_id != latest.external_chat_id {
                        latest.external_chat_id = session_start.external_chat_id.clone();
                        latest.lifecycle = ChatLifecycle::Open;
                        dirty = true;
                    }

                    if latest.hibernated {
                        latest.hibernated = false;
                        dirty = true;
                    }

                    if latest.backend_meta.pending_native_fork.take().is_some() {
                        dirty = true;
                    }

                    if used_native_fork && latest.pending_handoff_text.take().is_some() {
                        dirty = true;
                    }

                    if let Some(ref digest) = imported_handoff_fallback {
                        latest.pending_handoff_text = Some(digest.clone());
                        dirty = true;
                    }

                    if dirty {
                        latest.updated_at_ms = now_ms();

                        let _ = db.upsert_chat(&latest);
                    }

                    Some(latest)
                }
                None => None,
            }
        };

        let Some(updated_record) = updated_record else {
            client.close().await;
            self.revoke_mcp_chat(&request.chat_id);

            return Err(RuntimeError::not_found(format!(
                "Chat {} not found",
                request.chat_id.as_str()
            )));
        };

        self.cache_discovered_models_from_slots(
            &request.provider.id,
            &session_start.config_options,
        );

        if let Some(dormant) = self.get_active_chat(&request.chat_id) {
            dormant.sync_provider(
                request.provider.id.clone(),
                request.provider.kind(),
                Some(Arc::clone(&self.thought_level_memory)),
            );

            if used_native_fork {
                dormant.clear_pending_handoff();
            } else if let Some(digest) = imported_handoff_fallback {
                dormant.set_pending_handoff(Some(digest));
            }

            dormant.set_external_sync_monitoring_enabled(monitoring_enabled);
            dormant.set_allow_local_external_watermark_sync(allow_watermark_sync);

            dormant.set_auto_allow_mcp_in_auto_mode(provider_auto_allow_mcp_in_auto_mode(
                &request.provider,
            ));

            dormant.attach_client(
                session_start.external_chat_id,
                init_outcome.capabilities,
                client,
                events_rx,
            );

            dormant.apply_session_start_slots(session_start.config_options, session_start.commands);

            if external_was_up_to_date {
                dormant.record_local_external_write_and_followup(true);
            }

            return Ok(dormant);
        }

        let initial_slots = ViewSlots {
            phase: ChatPhase::Ready,
            title: updated_record.effective_title().to_string(),
            config_options: session_start.config_options,
            commands: session_start.commands,
            plan: updated_record.plan.clone(),
            usage: updated_record.usage,
            supports_images: Some(init_outcome.capabilities.supports_images),
            steering_mode: init_outcome.capabilities.steering_mode,
            ..ViewSlots::default()
        };

        let active = ActiveChat::open(ActiveChatInit {
            record: updated_record,
            initial_items: persisted_items,
            initial_slots,
            capabilities: init_outcome.capabilities,
            client: Some(client),
            events_rx: Some(events_rx),
            publisher_config: self.publisher_config(),
            db: Arc::clone(&self.db),
            blobs: Arc::clone(&self.blobs),
            thought_level_memory: Some(Arc::clone(&self.thought_level_memory)),
            mcp_approvals: Some(Arc::clone(&self.mcp_approvals)),
            auto_allow_mcp_in_auto_mode: provider_auto_allow_mcp_in_auto_mode(&request.provider),
        });

        active.set_external_sync_monitoring_enabled(monitoring_enabled);
        active.set_allow_local_external_watermark_sync(allow_watermark_sync);

        if external_was_up_to_date {
            active.record_local_external_write_and_followup(true);
        }

        self.register_active_chat(request.chat_id, Arc::clone(&active));

        Ok(active)
    }

    fn is_pending_native_fork_eligible(
        &self,
        pending: &PendingNativeFork,
        provider: &ProviderConfig,
    ) -> bool {
        if pending.source_provider_id != provider.id.as_str()
            || pending.source_provider_kind != provider.kind()
            || pending.source_external_chat_id.starts_with("local-")
        {
            return false;
        }

        let source_chat_id = ChatId::from(pending.source_chat_id.clone());

        if let Some(source_active) = self.get_active_chat(&source_chat_id) {
            if source_active.is_live() && is_chat_phase_working(source_active.phase()) {
                return false;
            }

            if source_active.external_chat_id().as_str() != pending.source_external_chat_id {
                return false;
            }

            if source_active.last_item_id().as_deref() != pending.source_last_item_id.as_deref() {
                return false;
            }
        }

        let db = self.db.lock();

        let Ok(Some(source_record)) = db.get_chat(&source_chat_id) else {
            return false;
        };

        if source_record.external_chat_id.as_str() != pending.source_external_chat_id {
            return false;
        }

        let Ok(tail) = db.get_transcript_tail(&source_chat_id, 1) else {
            return false;
        };

        if tail.total_items != pending.source_total_items {
            return false;
        }

        tail.items.last().map(|item| item.id().as_str()) == pending.source_last_item_id.as_deref()
    }

    pub async fn fork_chat(
        &self,
        request: ForkChatRequest,
    ) -> Result<Arc<ActiveChat>, RuntimeError> {
        let mut source_working = false;

        if let Some(source_active) = self.get_active_chat(&request.source_chat_id)
            && source_active.is_live()
        {
            source_working = is_chat_phase_working(source_active.phase());

            source_active.checkpoint_to_storage();
        }

        let (source_record, source_total) = {
            let db = self.db.lock();

            let Some(record) = db.get_chat(&request.source_chat_id)? else {
                return Err(RuntimeError::not_found(format!(
                    "Source chat {} not found",
                    request.source_chat_id.as_str()
                )));
            };

            let tail = db.get_transcript_tail(&request.source_chat_id, 1)?;

            (record, tail.total_items)
        };

        let new_chat_id = ChatId::from(Uuid::new_v4().to_string());
        let (env_overrides, unset_env) = self.resolve_provider_env(&request.provider)?;

        let additional_dirs = self
            .resolve_workspace_additional_dirs(&source_record.workspace_id, &source_record.cwd)?;

        let merged_mcp = self
            .prepare_chat_mcp_servers(
                &request.provider,
                &new_chat_id,
                &source_record.cwd,
                &additional_dirs,
                request.allow_html_file_read,
                request.mcp_servers,
            )
            .await?;

        let debug_log_path = self.resolve_debug_log_path(&request.provider);

        let (client, events_rx) = match self
            .client_factory
            .spawn_client(ClientSpawnRequest {
                provider: request.provider.clone(),
                cwd: PathBuf::from(&source_record.cwd),
                additional_dirs: additional_dirs.clone(),
                env_overrides,
                unset_env,
                mcp_servers: merged_mcp.clone(),
                mcp_bridge_binary: self.mcp_bridge_binary.clone(),
                debug_log_path,
            })
            .await
        {
            Ok(pair) => pair,
            Err(error) => {
                self.revoke_mcp_chat(&new_chat_id);

                return Err(error);
            }
        };

        let init_outcome = match client.initialize().await {
            Ok(outcome) => outcome,
            Err(error) => {
                client.close().await;
                self.revoke_mcp_chat(&new_chat_id);

                return Err(error);
            }
        };

        let max_seq_i64 = match request.max_seq_inclusive {
            Some(seq) => seq as i64,
            None if source_total > 0 => (source_total - 1) as i64,
            None => -1,
        };

        let is_truncated = request.max_seq_inclusive.is_some()
            && source_total > 0
            && (max_seq_i64 < 0 || (max_seq_i64 as usize + 1) < source_total);

        let can_try_native_fork = !is_truncated
            && !source_working
            && source_total > 0
            && !source_record
                .external_chat_id
                .as_str()
                .starts_with("local-")
            && source_record.provider_id.as_ref() == Some(&request.provider.id)
            && source_record.provider_kind == request.provider.kind()
            && init_outcome.capabilities.supports_fork;

        let (session_start, used_native_fork) = if can_try_native_fork {
            match client
                .fork_chat(
                    source_record.external_chat_id.clone(),
                    source_record.cwd.clone(),
                    additional_dirs.clone(),
                    merged_mcp.clone(),
                )
                .await
            {
                Ok(started) => (started, true),
                Err(error) => {
                    warn!(
                        source_chat_id = request.source_chat_id.as_str(),
                        error = %error,
                        "native fork failed; falling back to fresh session with handoff digest"
                    );

                    match client
                        .start_chat(source_record.cwd.clone(), additional_dirs, merged_mcp)
                        .await
                    {
                        Ok(fallback) => (fallback, false),
                        Err(start_error) => {
                            client.close().await;
                            self.revoke_mcp_chat(&new_chat_id);

                            return Err(start_error);
                        }
                    }
                }
            }
        } else {
            match client
                .start_chat(source_record.cwd.clone(), additional_dirs, merged_mcp)
                .await
            {
                Ok(started) => (started, false),
                Err(error) => {
                    client.close().await;
                    self.revoke_mcp_chat(&new_chat_id);

                    return Err(error);
                }
            }
        };

        let now = now_ms();

        let source_effective = source_record.effective_title().to_string();

        let fork_base = if source_effective.is_empty() {
            "New Chat"
        } else {
            source_effective.as_str()
        };

        let mut fork_record = ChatRecord {
            chat_id: new_chat_id.clone(),
            workspace_id: source_record.workspace_id,
            provider_id: Some(request.provider.id.clone()),
            provider_kind: request.provider.kind(),
            external_chat_id: session_start.external_chat_id,
            cwd: source_record.cwd,
            title: format!("{fork_base} (Fork)"),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            chat_kind: ChatKind::Main,
            parent_chat_id: Some(request.source_chat_id.clone()),
            forked_from_turn: None,
            forked_from_item_id: None,
            pending_handoff_text: None,
            tab_order: source_record.tab_order,
            last_mode_id: source_record.last_mode_id,
            last_model_id: source_record.last_model_id,
            last_thought_level: source_record.last_thought_level,
            usage: if used_native_fork {
                source_record.usage
            } else {
                None
            },
            plan: if is_truncated {
                Vec::new()
            } else {
                source_record.plan
            },
            backend_meta: ChatBackendMeta::default(),
            created_at_ms: now,
            updated_at_ms: now,
            archived_at_ms: None,
        };

        let fork_result = {
            let db = self.db.lock();

            if max_seq_i64 >= 0
                && let Ok(boundary_page) = db.get_transcript_page_before(
                    &request.source_chat_id,
                    max_seq_i64.saturating_add(1),
                    1,
                )
                && let Some(last_item) = boundary_page.items.last()
            {
                fork_record.forked_from_turn = Some(last_item.turn());
                fork_record.forked_from_item_id = Some(last_item.id().clone());
            }

            db.fork_chat_record(&fork_record, &request.source_chat_id, max_seq_i64)
                .and_then(|_| db.get_transcript_tail(&new_chat_id, MAX_HYDRATED_TRANSCRIPT_ITEMS))
        };

        let copied_items = match fork_result {
            Ok(page) => page.items,
            Err(error) => {
                client.close().await;
                self.revoke_mcp_chat(&new_chat_id);

                return Err(RuntimeError::Storage(error));
            }
        };

        if !used_native_fork {
            let handoff = build_fork_handoff_digest(
                &source_effective,
                &copied_items,
                source_record.chat_kind,
                DEFAULT_HANDOFF_CHAR_BUDGET,
            );

            if handoff.is_some() {
                fork_record.pending_handoff_text = handoff.clone();

                let patch = ChatRecordPatch {
                    pending_handoff_text: Some(handoff),
                    updated_at_ms: Some(now_ms()),
                    ..ChatRecordPatch::default()
                };

                let _ = self.db.lock().update_chat(&new_chat_id, &patch);
            }
        }

        let initial_slots = ViewSlots {
            phase: ChatPhase::Ready,
            title: fork_record.effective_title().to_string(),
            config_options: session_start.config_options,
            commands: session_start.commands,
            plan: fork_record.plan.clone(),
            usage: fork_record.usage,
            supports_images: Some(init_outcome.capabilities.supports_images),
            steering_mode: init_outcome.capabilities.steering_mode,
            ..ViewSlots::default()
        };

        let active = ActiveChat::open(ActiveChatInit {
            record: fork_record,
            initial_items: copied_items,
            initial_slots,
            capabilities: init_outcome.capabilities,
            client: Some(client),
            events_rx: Some(events_rx),
            publisher_config: self.publisher_config(),
            db: Arc::clone(&self.db),
            blobs: Arc::clone(&self.blobs),
            thought_level_memory: Some(Arc::clone(&self.thought_level_memory)),
            mcp_approvals: Some(Arc::clone(&self.mcp_approvals)),
            auto_allow_mcp_in_auto_mode: provider_auto_allow_mcp_in_auto_mode(&request.provider),
        });

        active.set_external_sync_monitoring_enabled(self.is_external_sync_monitoring_enabled());

        self.register_active_chat(new_chat_id, Arc::clone(&active));

        Ok(active)
    }

    pub fn attach_chat(
        &self,
        chat_id: &ChatId,
        page_size: Option<usize>,
    ) -> Result<(ChatSnapshot, broadcast::Receiver<ChatPatch>), RuntimeError> {
        if let Some(active) = self.get_active_chat(chat_id) {
            return Ok(active.attach(page_size));
        }

        let (record, persisted_items, auto_allow_mcp_in_auto_mode) = {
            let db = self.db.lock();

            let Some(record) = db.get_chat(chat_id)? else {
                return Err(RuntimeError::not_found(format!(
                    "Chat {} not found",
                    chat_id.as_str()
                )));
            };

            let page = db.get_transcript_tail(chat_id, MAX_HYDRATED_TRANSCRIPT_ITEMS)?;

            let resolved_provider_id = record
                .provider_id
                .clone()
                .unwrap_or_else(|| ProviderId::from(record.provider_kind.as_str()));

            let auto_allow_mcp = db
                .get_provider(&resolved_provider_id)
                .ok()
                .flatten()
                .is_some_and(|provider| provider_auto_allow_mcp_in_auto_mode(&provider));

            (record, page.items, auto_allow_mcp)
        };

        let initial_slots = ViewSlots {
            phase: ChatPhase::Idle,
            title: record.effective_title().to_string(),
            plan: record.plan.clone(),
            usage: record.usage,
            ..ViewSlots::default()
        };

        let dormant = ActiveChat::open(ActiveChatInit {
            record,
            initial_items: persisted_items,
            initial_slots,
            capabilities: ClientCapabilities::default(),
            client: None,
            events_rx: None,
            publisher_config: self.publisher_config(),
            db: Arc::clone(&self.db),
            blobs: Arc::clone(&self.blobs),
            thought_level_memory: Some(Arc::clone(&self.thought_level_memory)),
            mcp_approvals: Some(Arc::clone(&self.mcp_approvals)),
            auto_allow_mcp_in_auto_mode,
        });

        dormant.set_tokio_handle(self.resolve_tokio_handle());
        dormant.set_external_sync_monitoring_enabled(self.is_external_sync_monitoring_enabled());

        let (registered, was_inserted) = {
            let mut chats = self.active_chats.lock();

            if let Some(existing) = chats.get(chat_id) {
                (Arc::clone(existing), false)
            } else {
                chats.insert(chat_id.clone(), Arc::clone(&dormant));

                (dormant, true)
            }
        };

        if was_inserted {
            self.ensure_chat_event_observer(&registered, None);

            self.host_events.emit(HostEvent::ChatSummaryChanged {
                chat_id: chat_id.clone(),
            });
        }

        Ok(registered.attach(page_size))
    }

    pub fn open_subagent(
        &self,
        chat_id: &ChatId,
        subagent_id: SubagentId,
        page_size: Option<usize>,
    ) -> Option<(SubagentViewSnapshot, SubagentStreamHandle)> {
        if let Some(active) = self.get_active_chat(chat_id)
            && let Some((snapshot, handle, needs_history_load)) =
                active.open_subagent(&subagent_id, page_size)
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

        let snapshot = load_dormant_subagent_snapshot(
            chat_id,
            &subagent_id,
            page_size.unwrap_or(DEFAULT_PAGE_SIZE),
            &self.db.lock(),
        )?;

        Some((snapshot, SubagentStreamHandle::read_only(subagent_id)))
    }

    pub fn load_subagent_page(
        &self,
        chat_id: &ChatId,
        subagent_id: &SubagentId,
        before_index: usize,
        page_size: usize,
    ) -> Option<ChatSnapshot> {
        if let Some(active) = self.get_active_chat(chat_id) {
            return active.load_subagent_page(subagent_id, before_index, page_size);
        }

        let db = self.db.lock();

        let summary = db
            .list_chat_subagents(chat_id)
            .ok()?
            .into_iter()
            .find(|rec| &rec.summary.subagent_id == subagent_id)?
            .summary;

        load_dormant_subagent_page(chat_id, subagent_id, &summary, before_index, page_size, &db)
    }

    pub async fn stop_subagent(
        &self,
        chat_id: &ChatId,
        subagent_id: SubagentId,
    ) -> Result<SubagentStopOutcome, RuntimeError> {
        let Some(active) = self.get_active_chat(chat_id) else {
            return Ok(SubagentStopOutcome::NotRunning);
        };

        active.stop_subagent(subagent_id).await
    }

    pub async fn stop_background_task(
        &self,
        chat_id: &ChatId,
        task_id: BackgroundTaskId,
    ) -> Result<SubagentStopOutcome, RuntimeError> {
        let Some(active) = self.get_active_chat(chat_id) else {
            return Ok(SubagentStopOutcome::NotRunning);
        };

        active.stop_background_task(task_id).await
    }

    pub fn outline(&self, chat_id: &ChatId) -> Result<ConversationOutline, RuntimeError> {
        if let Some(active) = self.get_active_chat(chat_id) {
            return Ok(active.outline());
        }

        self.db
            .lock()
            .get_conversation_outline(chat_id)?
            .ok_or_else(|| RuntimeError::not_found(format!("Chat {} not found", chat_id.as_str())))
    }

    pub fn set_artifact_status(
        &self,
        chat_id: &ChatId,
        artifact_id: &str,
        status: ArtifactStatus,
    ) -> Result<bool, RuntimeError> {
        let active = self.require_active_chat(chat_id)?;

        Ok(active.set_artifact_status(artifact_id, status))
    }

    pub fn submit_prompt(
        &self,
        chat_id: &ChatId,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
    ) -> Result<(), RuntimeError> {
        let active = self.require_active_chat(chat_id)?;

        active.submit_prompt(text, attachments, references)
    }

    pub async fn cancel_turn(&self, chat_id: &ChatId) -> Result<(), RuntimeError> {
        let active = self.require_active_chat(chat_id)?;

        active.cancel_turn().await
    }

    pub async fn rewind_chat(
        &self,
        request: RewindRuntimeRequest,
    ) -> Result<RewindRuntimeOutcome, RuntimeError> {
        let active = match self.get_active_chat(&request.chat_id) {
            Some(existing) if existing.is_live() => existing,
            _ => {
                self.resume_chat(ResumeChatRequest {
                    chat_id: request.chat_id.clone(),
                    provider: request.provider.clone(),
                    mcp_servers: request.mcp_servers.clone(),
                    allow_html_file_read: request.allow_html_file_read,
                })
                .await?
            }
        };

        let active_cwd = active.cwd();
        let active_workspace_id = active.workspace_id();

        let additional_dirs =
            self.resolve_workspace_additional_dirs(&active_workspace_id, &active_cwd)?;

        let merged_mcp = self
            .prepare_chat_mcp_servers(
                &request.provider,
                &request.chat_id,
                &active_cwd,
                &additional_dirs,
                request.allow_html_file_read,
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
    ) -> Result<(), RuntimeError> {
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

    pub fn respond_question(
        &self,
        chat_id: &ChatId,
        question_request_id: &str,
        decision: QuestionDecision,
    ) -> Result<(), RuntimeError> {
        let active = self.require_active_chat(chat_id)?;

        active.respond_question(question_request_id, decision)
    }

    pub fn respond_url(
        &self,
        chat_id: &ChatId,
        elicitation_request_id: &str,
        decision: UrlDecision,
    ) -> Result<(), RuntimeError> {
        let active = self.require_active_chat(chat_id)?;

        active.respond_url(elicitation_request_id, decision)
    }

    pub async fn set_mode(&self, chat_id: &ChatId, mode_id: String) -> Result<(), RuntimeError> {
        let active = self.require_active_chat(chat_id)?;

        active.set_mode(mode_id).await
    }

    pub fn update_dormant_chat_provider(
        &self,
        chat_id: &ChatId,
        provider_id: ProviderId,
        provider_kind: ProviderKind,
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
    ) -> Result<(), RuntimeError> {
        let active = self.require_active_chat(chat_id)?;

        active.set_config_option(config_id, value).await
    }

    fn chat_lifecycle_lock(&self, chat_id: &ChatId) -> Arc<AsyncMutex<()>> {
        let mut states = self.chat_lifecycle_states.lock();

        Arc::clone(
            &states
                .entry(chat_id.clone())
                .or_insert_with(|| ChatLifecycleState {
                    lock: Arc::new(AsyncMutex::new(())),
                    epoch: 0,
                    pending_hibernate_epoch: None,
                })
                .lock,
        )
    }

    async fn lock_chat_lifecycle(&self, chat_id: &ChatId) -> ChatLifecycleGuard<'_> {
        let lock = self.chat_lifecycle_lock(chat_id);
        let guard = Arc::clone(&lock).lock_owned().await;

        ChatLifecycleGuard {
            runtime: self,
            chat_id: chat_id.clone(),
            lock,
            _guard: Some(guard),
        }
    }

    fn bump_chat_lifecycle_epoch(&self, chat_id: &ChatId, pending_hibernate: bool) -> u64 {
        let next_epoch = self.next_lifecycle_epoch.fetch_add(1, Ordering::AcqRel);

        let mut states = self.chat_lifecycle_states.lock();

        let state = states
            .entry(chat_id.clone())
            .or_insert_with(|| ChatLifecycleState {
                lock: Arc::new(AsyncMutex::new(())),
                epoch: 0,
                pending_hibernate_epoch: None,
            });

        state.epoch = next_epoch;
        state.pending_hibernate_epoch = pending_hibernate.then_some(next_epoch);

        next_epoch
    }

    fn consume_pending_hibernate_epoch(&self, chat_id: &ChatId, expected_epoch: u64) -> bool {
        let mut states = self.chat_lifecycle_states.lock();

        let Some(state) = states.get_mut(chat_id) else {
            return false;
        };

        if state.epoch != expected_epoch {
            return false;
        }

        if state.pending_hibernate_epoch == Some(expected_epoch) {
            state.pending_hibernate_epoch = None;
        }

        true
    }

    fn prune_unused_lifecycle_state(&self, chat_id: &ChatId, held_lock: &Arc<AsyncMutex<()>>) {
        let mut states = self.chat_lifecycle_states.lock();

        let should_remove = states.get(chat_id).is_some_and(|state| {
            Arc::ptr_eq(&state.lock, held_lock)
                && Arc::strong_count(&state.lock) == 2
                && state.pending_hibernate_epoch.is_none()
        });

        if should_remove {
            states.remove(chat_id);
        }
    }

    /// Synchronously records hibernation intent in SQLite and returns an epoch token for
    /// [`Self::finish_hibernate_chat`], preventing out-of-order teardown if the user resumes
    /// before the async hibernation task starts.
    pub fn begin_hibernate_chat(&self, chat_id: &ChatId) -> u64 {
        let epoch = self.bump_chat_lifecycle_epoch(chat_id, true);

        let _ = self.db.lock().update_chat(
            chat_id,
            &ChatRecordPatch {
                hibernated: Some(true),
                ..ChatRecordPatch::default()
            },
        );

        self.host_events.emit(HostEvent::ChatSummaryChanged {
            chat_id: chat_id.clone(),
        });

        epoch
    }

    /// Synchronously clears the persisted hibernation flag and advances the lifecycle epoch
    /// so any queued hibernation teardown for an older epoch becomes a no-op.
    pub fn begin_resume_chat(&self, chat_id: &ChatId) -> u64 {
        let epoch = self.bump_chat_lifecycle_epoch(chat_id, false);

        let _ = self.db.lock().update_chat(
            chat_id,
            &ChatRecordPatch {
                hibernated: Some(false),
                ..ChatRecordPatch::default()
            },
        );

        self.host_events.emit(HostEvent::ChatSummaryChanged {
            chat_id: chat_id.clone(),
        });

        epoch
    }

    /// Completes async hibernation teardown for `expected_epoch`: revokes MCP access, stops the
    /// agent process, checkpoints SQLite state, and evicts the `ActiveChat` from memory.
    pub async fn finish_hibernate_chat(&self, chat_id: &ChatId, expected_epoch: u64) {
        let _lifecycle = self.lock_chat_lifecycle(chat_id).await;

        if !self.consume_pending_hibernate_epoch(chat_id, expected_epoch) {
            return;
        }

        self.revoke_mcp_chat(chat_id);

        if let Some(active) = self.get_active_chat(chat_id) {
            active.hibernate().await;

            let mut chats = self.active_chats.lock();

            if chats
                .get(chat_id)
                .is_some_and(|existing| Arc::ptr_eq(existing, &active))
            {
                chats.remove(chat_id);
            }
        }
    }

    pub async fn hibernate_chat(&self, chat_id: &ChatId) {
        let epoch = self.begin_hibernate_chat(chat_id);

        self.finish_hibernate_chat(chat_id, epoch).await;
    }

    /// Tears down any stale client process and attaches a fresh one with current provider config.
    pub async fn reconnect_chat(
        &self,
        request: ResumeChatRequest,
    ) -> Result<Arc<ActiveChat>, RuntimeError> {
        let chat_id = request.chat_id.clone();
        let provider_id = request.provider.id.clone();
        let _lifecycle = self.lock_chat_lifecycle(&chat_id).await;

        self.revoke_mcp_chat(&chat_id);

        if let Some(active) = self.get_active_chat(&chat_id) {
            active.prepare_reconnect().await;
        }

        let has_other_live_provider_chat = {
            let chats = self.active_chats.lock();

            chats.iter().any(|(id, chat)| {
                id != &chat_id && chat.is_live() && chat.provider_id() == provider_id
            })
        };

        if !has_other_live_provider_chat {
            self.client_factory
                .invalidate_provider_pools(Some(&provider_id))
                .await;
        }

        match self.resume_chat_locked(request).await {
            Ok(active) => Ok(active),
            Err(error) => {
                if let Some(active) = self.get_active_chat(&chat_id) {
                    if error.code() == DomainErrorCode::AuthRequired {
                        active.mark_auth_required(error.user_message());
                    } else {
                        active.mark_error(error.user_message());
                    }
                }

                Err(error)
            }
        }
    }

    fn record_resume_auth_failure(&self, chat_id: &ChatId, error: &RuntimeError) {
        if error.code() == DomainErrorCode::AuthRequired
            && let Some(active) = self.get_active_chat(chat_id)
        {
            active.mark_auth_required(error.user_message());
        }
    }

    pub async fn close_chat(&self, chat_id: &ChatId) {
        let _lifecycle = self.lock_chat_lifecycle(chat_id).await;

        self.close_chat_locked(chat_id, true).await;

        let _ = self.db.lock().close_chat_tab(chat_id, now_ms());

        self.host_events.emit(HostEvent::ChatSummaryChanged {
            chat_id: chat_id.clone(),
        });
    }

    pub async fn close_chat_without_db(&self, chat_id: &ChatId, persist_checkpoint: bool) {
        let _lifecycle = self.lock_chat_lifecycle(chat_id).await;

        self.close_chat_locked(chat_id, persist_checkpoint).await;
    }

    async fn close_chat_locked(&self, chat_id: &ChatId, persist_checkpoint: bool) {
        self.bump_chat_lifecycle_epoch(chat_id, false);
        self.revoke_mcp_chat(chat_id);

        let removed = self.active_chats.lock().remove(chat_id);

        if let Some(active) = removed {
            if persist_checkpoint {
                active.close().await;
            } else {
                active.close_without_checkpoint().await;
            }
        }
    }

    pub async fn archive_chat(&self, chat_id: &ChatId) {
        let _lifecycle = self.lock_chat_lifecycle(chat_id).await;

        self.bump_chat_lifecycle_epoch(chat_id, false);
        self.revoke_mcp_chat(chat_id);

        let removed = self.active_chats.lock().remove(chat_id);

        if let Some(active) = removed {
            active.close().await;
        }

        let _ = self.db.lock().archive_chat(chat_id, now_ms());

        self.host_events.emit(HostEvent::ChatSummaryChanged {
            chat_id: chat_id.clone(),
        });
    }

    pub async fn delete_chat(&self, chat_id: &ChatId) -> Result<bool, RuntimeError> {
        let _lifecycle = self.lock_chat_lifecycle(chat_id).await;

        self.bump_chat_lifecycle_epoch(chat_id, false);
        self.revoke_mcp_chat(chat_id);

        let removed = self.active_chats.lock().remove(chat_id);

        if let Some(active) = removed {
            active.close().await;
        }

        let deleted = self
            .db
            .lock()
            .delete_chat(chat_id, &ChatDeleteOptions::default())?;

        if deleted {
            self.host_events.emit(HostEvent::ChatDeleted {
                chat_id: chat_id.clone(),
            });
        }

        Ok(deleted)
    }

    pub async fn steer_prompt(
        &self,
        chat_id: &ChatId,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
    ) -> Result<(), RuntimeError> {
        let active = self.require_active_chat(chat_id)?;

        active.steer_prompt(text, attachments, references).await
    }

    pub async fn steer_queued_prompt(
        &self,
        chat_id: &ChatId,
        item_id: &str,
    ) -> Result<(), RuntimeError> {
        let active = self.require_active_chat(chat_id)?;

        active.steer_queued_prompt(item_id).await
    }

    pub fn remove_queued_prompt(
        &self,
        chat_id: &ChatId,
        item_id: &str,
    ) -> Result<bool, RuntimeError> {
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
    ) -> Result<bool, RuntimeError> {
        let active = self.require_active_chat(chat_id)?;

        active.update_queued_prompt(item_id, text, attachments, references)
    }

    pub fn move_queued_prompt(
        &self,
        chat_id: &ChatId,
        item_id: &str,
        delta: isize,
    ) -> Result<bool, RuntimeError> {
        let active = self.require_active_chat(chat_id)?;

        Ok(active.move_queued_prompt(item_id, delta))
    }

    pub fn set_queued_prompt_editing(
        &self,
        chat_id: &ChatId,
        item_id: &str,
        editing: bool,
    ) -> Result<bool, RuntimeError> {
        let active = self.require_active_chat(chat_id)?;

        active.set_queued_prompt_editing(item_id, editing)
    }

    pub fn clear_queued_prompt_editing(&self, chat_id: &ChatId) -> Result<bool, RuntimeError> {
        let Some(active) = self.get_active_chat(chat_id) else {
            return Ok(false);
        };

        active.clear_queued_prompt_editing()
    }

    pub fn pause_queue(&self, chat_id: &ChatId) -> Result<(), RuntimeError> {
        let active = self.require_active_chat(chat_id)?;

        active.pause_queue();

        Ok(())
    }

    pub fn resume_queue(&self, chat_id: &ChatId) -> Result<(), RuntimeError> {
        let active = self.require_active_chat(chat_id)?;

        active.resume_queue()
    }

    pub fn clear_queue(&self, chat_id: &ChatId) -> Result<(), RuntimeError> {
        let active = self.require_active_chat(chat_id)?;

        active.clear_queue();

        Ok(())
    }

    /// Loads bounded background task log output from disk or task summary previews.
    pub fn load_background_task_output(
        &self,
        chat_id: &ChatId,
        task_id: &BackgroundTaskId,
    ) -> Result<Option<BackgroundTaskOutputSnapshot>, RuntimeError> {
        let (task, external_chat_id) = if let Some(active) = self.get_active_chat(chat_id) {
            let found = active
                .slots()
                .background_tasks
                .into_iter()
                .flatten()
                .find(|entry| &entry.task_id == task_id);

            (found, Some(active.external_chat_id().as_str().to_string()))
        } else {
            let db = self.db.lock();
            let tasks = db.list_chat_background_tasks(chat_id)?;

            let found = tasks
                .into_iter()
                .find(|entry| &entry.summary.task_id == task_id)
                .map(|entry| entry.summary);

            let ext = db
                .get_chat(chat_id)?
                .map(|record| record.external_chat_id.as_str().to_string());

            (found, ext)
        };

        Ok(task.map(|entry| {
            load_background_task_output_blocking(
                chat_id.clone(),
                entry,
                external_chat_id.as_deref(),
            )
        }))
    }

    /// Queries enabled ACP and DSH providers via their native `list_chats` RPC.
    pub async fn list_remote_external_chats(
        &self,
        providers: &[ProviderConfig],
        cwd: String,
    ) -> Vec<DiscoveredRemoteChat> {
        let mut results = Vec::new();

        for provider in providers {
            if !provider.enabled
                || !matches!(provider.kind(), ProviderKind::Acp | ProviderKind::Dsh)
            {
                continue;
            }

            let Ok((env_overrides, unset_env)) = self.resolve_provider_env(provider) else {
                continue;
            };

            let debug_log_path = self.resolve_debug_log_path(provider);

            let spawn_res = timeout(
                MODEL_DISCOVERY_TIMEOUT,
                self.client_factory.spawn_client(ClientSpawnRequest {
                    provider: provider.clone(),
                    cwd: PathBuf::from(&cwd),
                    additional_dirs: Vec::new(),
                    env_overrides,
                    unset_env,
                    mcp_servers: Vec::new(),
                    mcp_bridge_binary: self.mcp_bridge_binary.clone(),
                    debug_log_path,
                }),
            )
            .await;

            let Ok(Ok((client, _events_rx))) = spawn_res else {
                continue;
            };

            let listed = match timeout(MODEL_DISCOVERY_TIMEOUT, client.initialize()).await {
                Ok(Ok(_)) => match timeout(
                    MODEL_DISCOVERY_TIMEOUT,
                    client.list_chats(Some(cwd.clone())),
                )
                .await
                {
                    Ok(Ok(chats)) => chats,
                    _ => Vec::new(),
                },
                _ => Vec::new(),
            };

            client.close().await;

            for chat in listed {
                results.push(DiscoveredRemoteChat {
                    provider_id: provider.id.clone(),
                    provider_kind: provider.kind(),
                    chat,
                });
            }
        }

        results
    }

    /// Reloads an imported chat's transcript from its external JSONL file on disk,
    /// refreshes its sync watermark, and reconnects the live agent process if active.
    pub async fn reload_external_chat(
        &self,
        chat_id: &ChatId,
        provider: Option<ProviderConfig>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> Result<(ChatRecord, ExternalChatSyncStatus), RuntimeError> {
        let _lifecycle = self.lock_chat_lifecycle(chat_id).await;

        let was_live = self
            .get_active_chat(chat_id)
            .is_some_and(|active| active.is_live());

        let record = self.db.lock().get_chat(chat_id)?.ok_or_else(|| {
            RuntimeError::not_found(format!("Chat {} not found", chat_id.as_str()))
        })?;

        let import_meta = record.backend_meta.external_import.clone().ok_or_else(|| {
            RuntimeError::invalid_request("Chat is not an imported external session")
        })?;

        let file_path = import_meta
            .file_path
            .clone()
            .ok_or_else(|| RuntimeError::invalid_request("External session has no local file"))?;

        let items =
            hydrate_external_chat_file(import_meta.source, Path::new(&file_path), &self.blobs);

        let disk_watermark = read_file_watermark(Path::new(&file_path));

        // Close any active instance without overwriting SQLite with stale in-memory items.
        self.close_chat_locked(chat_id, false).await;

        let updated_record = {
            let db = self.db.lock();

            if !items.is_empty() {
                db.replace_transcript(chat_id, &items)?;
            }

            let mut next_record = db.get_chat(chat_id)?.ok_or_else(|| {
                RuntimeError::not_found(format!("Chat {} not found", chat_id.as_str()))
            })?;

            if let Some(meta) = next_record.backend_meta.external_import.as_mut() {
                if let Some(disk) = disk_watermark {
                    meta.synced_mtime_ms = Some(disk.mtime_ms);
                    meta.synced_size_bytes = Some(disk.size_bytes);
                }

                meta.dismissed_mtime_ms = None;
                meta.dismissed_size_bytes = None;
                meta.last_local_write_at_ms = None;
            }

            let reload_now = now_ms();

            next_record.updated_at_ms = next_record.updated_at_ms.max(reload_now);

            db.update_chat(
                chat_id,
                &ChatRecordPatch {
                    backend_meta: Some(next_record.backend_meta.clone()),
                    updated_at_ms: Some(next_record.updated_at_ms),
                    ..ChatRecordPatch::default()
                },
            )?;

            next_record
        };

        if was_live && let Some(provider_cfg) = provider {
            let _ = self
                .resume_chat_locked(ResumeChatRequest {
                    chat_id: chat_id.clone(),
                    provider: provider_cfg,
                    mcp_servers,
                    allow_html_file_read: false,
                })
                .await;
        }

        let final_record = self.db.lock().get_chat(chat_id)?.unwrap_or(updated_record);
        let sync_status = inspect_chat_external_sync(&final_record, now_ms());

        Ok((final_record, sync_status))
    }

    pub async fn shutdown(&self) {
        let chats: Vec<Arc<ActiveChat>> =
            self.active_chats.lock().drain().map(|(_, v)| v).collect();

        for chat in chats {
            chat.close().await;
        }

        self.client_factory.shutdown().await;

        if let Some(mcp_server) = self.mcp_server.get() {
            mcp_server.shutdown().await;
        }
    }

    fn require_active_chat(&self, chat_id: &ChatId) -> Result<Arc<ActiveChat>, RuntimeError> {
        self.get_active_chat(chat_id).ok_or_else(|| {
            RuntimeError::not_found(format!("Chat {} is not active", chat_id.as_str()))
        })
    }

    fn publisher_config(&self) -> ViewPublisherConfig {
        ViewPublisherConfig {
            coalesce_ms: self.coalesce_ms.load(Ordering::Relaxed),
            ..ViewPublisherConfig::default()
        }
    }
}

fn provider_debug_log_enabled(options: &ProviderOptions) -> bool {
    match options {
        ProviderOptions::Antigravity(opts) => opts.debug_log,
        ProviderOptions::Claude(opts) => opts.debug_log,
        ProviderOptions::Codex(opts) => opts.debug_log,
        ProviderOptions::Dsh(opts) => opts.debug_log,
        ProviderOptions::Acp(opts) => opts.debug_log,
    }
}

fn resolve_provider_debug_log_path(
    debug_log_dir: Option<&Path>,
    provider: &ProviderConfig,
    timestamp_ms: u64,
) -> Option<PathBuf> {
    if !provider_debug_log_enabled(&provider.options) {
        return None;
    }

    let logs_dir = debug_log_dir
        .map(PathBuf::from)
        .unwrap_or_else(|| env::temp_dir().join("niumadev-logs"));

    let sanitized: String = provider
        .id
        .as_str()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();

    let prefix = if sanitized.is_empty() {
        "provider"
    } else {
        sanitized.as_str()
    };

    Some(logs_dir.join(format!("{prefix}-{timestamp_ms}.log")))
}

fn build_acp_launch_config(request: &ClientSpawnRequest) -> Result<AcpLaunchConfig, RuntimeError> {
    match &request.provider.options {
        ProviderOptions::Antigravity(opts) => {
            let command = if opts.binary_path.trim().is_empty() {
                "agy".to_string()
            } else {
                opts.binary_path.clone()
            };

            let mut args = vec!["acp".to_string()];

            let endpoint = request.provider.options.custom_api_endpoint();

            if !endpoint.is_empty() && !antigravity_args_have_endpoint(&opts.extra_args) {
                args.push("--cloud_code_endpoint".to_string());
                args.push(endpoint.to_string());
            }

            args.extend(opts.extra_args.clone());

            let cwd_str = request.cwd.to_string_lossy();

            for dir in sanitize_additional_dirs(&cwd_str, &request.additional_dirs) {
                args.push("--add-dir".to_string());
                args.push(dir);
            }

            if let Some(log_path) = &request.debug_log_path
                && !args
                    .iter()
                    .any(|arg| arg == "--log-file" || arg.starts_with("--log-file="))
            {
                args.push("--log-file".to_string());
                args.push(log_path.to_string_lossy().into_owned());
            }

            Ok(AcpLaunchConfig {
                command,
                args,
                cwd: request.cwd.clone(),
                env_overrides: request.env_overrides.clone(),
                unset_env: request.unset_env.clone(),
                dialect: AcpDialect::Antigravity,
                mcp_bridge_binary: request.mcp_bridge_binary.clone(),
                debug_log_path: request.debug_log_path.clone(),
            })
        }
        ProviderOptions::Acp(opts) => {
            let preset = opts
                .preset
                .as_deref()
                .and_then(|id| ACP_PRESETS.iter().find(|entry| entry.id == id));

            let command = if opts.command.trim().is_empty() {
                preset
                    .map(|entry| entry.default_command.to_string())
                    .unwrap_or_default()
            } else {
                opts.command.clone()
            };

            if command.trim().is_empty() {
                return Err(RuntimeError::invalid_request(
                    "ACP provider command cannot be empty",
                ));
            }

            let args = if opts.args.is_empty() {
                preset
                    .map(|entry| {
                        entry
                            .default_args
                            .iter()
                            .map(|s| (*s).to_string())
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                opts.args.clone()
            };

            let dialect = match opts.preset.as_deref() {
                Some("opencode") => AcpDialect::OpenCode,
                _ => AcpDialect::Generic,
            };

            Ok(AcpLaunchConfig {
                command,
                args,
                cwd: request.cwd.clone(),
                env_overrides: request.env_overrides.clone(),
                unset_env: request.unset_env.clone(),
                dialect,
                mcp_bridge_binary: request.mcp_bridge_binary.clone(),
                debug_log_path: request.debug_log_path.clone(),
            })
        }
        ProviderOptions::Claude(_) | ProviderOptions::Codex(_) | ProviderOptions::Dsh(_) => {
            Err(RuntimeError::unsupported(format!(
                "Provider backend '{}' does not use ACP transport",
                request.provider.kind().as_str()
            )))
        }
    }
}

/// Returns the default built-in provider configurations seeded into a fresh SQLite database.
fn provider_auto_allow_mcp_in_auto_mode(provider: &ProviderConfig) -> bool {
    matches!(
        &provider.options,
        ProviderOptions::Antigravity(opts) if opts.auto_allow_mcp_in_auto_mode
    )
}

pub fn default_builtin_providers() -> Vec<ProviderConfig> {
    vec![
        ProviderConfig {
            id: ProviderId::from(BUILTIN_ANTIGRAVITY_PROVIDER_ID),
            name: "Antigravity".to_string(),
            icon: "antigravity".to_string(),
            accent_color: Some("#2f75c3".to_string()),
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
            models: None,
            prompt_cache_ttl: None,
            sort_order: 0,
        },
        ProviderConfig {
            id: ProviderId::from(BUILTIN_CLAUDE_CODE_PROVIDER_ID),
            name: "Claude Code".to_string(),
            icon: "claudecode".to_string(),
            accent_color: Some("#d97706".to_string()),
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
            models: None,
            prompt_cache_ttl: None,
            sort_order: 1,
        },
        ProviderConfig {
            id: ProviderId::from(BUILTIN_CODEX_PROVIDER_ID),
            name: "Codex".to_string(),
            icon: "codex".to_string(),
            accent_color: Some("#10b981".to_string()),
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
            models: None,
            prompt_cache_ttl: None,
            sort_order: 2,
        },
        ProviderConfig {
            id: ProviderId::from(BUILTIN_DSH_PROVIDER_ID),
            name: "DeepSeek".to_string(),
            icon: "deepseek".to_string(),
            accent_color: Some("#6366f1".to_string()),
            enabled: true,
            is_builtin: true,
            options: ProviderOptions::Dsh(DshProviderOptions {
                binary_path: String::new(),
                home_path: String::new(),
                allow_bypass_permissions: true,
                extra_args: Vec::new(),
                debug_log: false,
                custom_api: None,
            }),
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: 3,
        },
    ]
}

fn resolve_pending_native_fork(
    source: &ChatRecord,
    total_items: usize,
    last_item_id: Option<&TranscriptItemId>,
    is_truncated: bool,
    allow_native_fork: bool,
) -> Option<PendingNativeFork> {
    if !allow_native_fork || is_truncated || total_items == 0 {
        return None;
    }

    let source_provider_id = source.provider_id.as_ref()?.as_str();
    let last_id_str = last_item_id.map(|id| id.as_str().to_string());

    if !source.external_chat_id.as_str().starts_with("local-") {
        return Some(PendingNativeFork {
            source_chat_id: source.chat_id.as_str().to_string(),
            source_external_chat_id: source.external_chat_id.as_str().to_string(),
            source_provider_id: source_provider_id.to_string(),
            source_provider_kind: source.provider_kind,
            source_total_items: total_items,
            source_last_item_id: last_id_str,
        });
    }

    let inherited = source.backend_meta.pending_native_fork.as_ref()?;

    if inherited.source_provider_id == source_provider_id
        && inherited.source_provider_kind == source.provider_kind
        && inherited.source_total_items == total_items
        && inherited.source_last_item_id == last_id_str
    {
        Some(inherited.clone())
    } else {
        None
    }
}

/// Sets or clears a persisted chat's user-authored `custom_title`.
/// Passing `None` or a blank string clears the override and restores the harness auto title.
pub fn rename_chat_in_db(
    db: &SqliteDatabase,
    chat_id: &ChatId,
    custom_title: Option<&str>,
) -> Result<Option<ChatRecord>, RuntimeError> {
    let normalized = custom_title
        .map(normalize_chat_title)
        .filter(|value| !value.is_empty());

    Ok(db.rename_chat(chat_id, normalized.as_deref(), now_ms())?)
}

/// Duplicates a persisted chat record and its transcript prefix up to an optional `up_to_turn`
/// boundary inside SQLite, attaching both native-fork metadata (when non-truncated) and a bounded
/// context handoff digest fallback for the branched chat.
pub fn fork_local_chat_in_db(
    db: &SqliteDatabase,
    source_chat_id: &ChatId,
    title: Option<String>,
    up_to_turn: Option<u32>,
) -> Result<ChatRecord, RuntimeError> {
    fork_local_chat_in_db_with_options(db, source_chat_id, title, up_to_turn, true)
}

fn fork_local_chat_in_db_with_options(
    db: &SqliteDatabase,
    source_chat_id: &ChatId,
    title: Option<String>,
    up_to_turn: Option<u32>,
    allow_native_fork: bool,
) -> Result<ChatRecord, RuntimeError> {
    let source = db
        .get_chat(source_chat_id)?
        .ok_or_else(|| RuntimeError::not_found("Source chat not found"))?;

    let total_items = db.get_transcript_tail(source_chat_id, 1)?.total_items;

    let slice = db.get_transcript_slice(
        source_chat_id,
        &TranscriptSliceFilter {
            max_turn: up_to_turn,
            through_item_id: None,
        },
    )?;

    if let Some(turn) = up_to_turn
        && slice.items.is_empty()
        && total_items > 0
    {
        return Err(RuntimeError::not_found(format!(
            "Turn {turn} not found in source chat"
        )));
    }

    let is_truncated = up_to_turn.is_some() && slice.items.len() < total_items;

    let forked_from_turn = up_to_turn.or_else(|| slice.items.last().map(TranscriptItem::turn));
    let forked_from_item_id = slice.items.last().map(|item| item.id().clone());

    let source_effective = source.effective_title().to_string();

    let pending_handoff_text = build_fork_handoff_digest(
        &source_effective,
        &slice.items,
        source.chat_kind,
        DEFAULT_HANDOFF_CHAR_BUDGET,
    );

    let backend_meta = ChatBackendMeta {
        pending_native_fork: resolve_pending_native_fork(
            &source,
            total_items,
            forked_from_item_id.as_ref(),
            is_truncated,
            allow_native_fork,
        ),
        ..ChatBackendMeta::default()
    };

    let now = now_ms();
    let chat_id = ChatId::from(Uuid::new_v4().to_string());

    let base_title = if source_effective.is_empty() {
        "New Chat"
    } else {
        source_effective.as_str()
    };

    let resolved_title = title
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| match up_to_turn {
            Some(turn) if is_truncated => format!("{base_title} (Fork #{turn})"),
            _ => format!("{base_title} (Fork)"),
        });

    let record = ChatRecord {
        chat_id: chat_id.clone(),
        workspace_id: source.workspace_id,
        provider_id: source.provider_id,
        provider_kind: source.provider_kind,
        external_chat_id: ExternalChatId::from(format!("local-{}", chat_id.as_str())),
        cwd: source.cwd,
        title: resolved_title,
        custom_title: None,
        lifecycle: ChatLifecycle::Open,
        hibernated: false,
        chat_kind: source.chat_kind,
        parent_chat_id: Some(source_chat_id.clone()),
        forked_from_turn,
        forked_from_item_id,
        pending_handoff_text,
        tab_order: now as i64,
        last_mode_id: source.last_mode_id,
        last_model_id: source.last_model_id,
        last_thought_level: source.last_thought_level,
        usage: None,
        plan: if is_truncated {
            Vec::new()
        } else {
            source.plan
        },
        backend_meta,
        created_at_ms: now,
        updated_at_ms: now,
        archived_at_ms: None,
    };

    db.fork_chat_record(&record, source_chat_id, slice.max_seq)?;

    Ok(record)
}

#[cfg(test)]
mod tests {
    use nmd_protocol::provider::AcpProviderOptions;

    use super::*;

    #[test]
    fn acp_launch_config_forwards_unset_env_and_debug_log_file() {
        let mut antigravity = default_builtin_providers()
            .into_iter()
            .find(|p| matches!(p.options, ProviderOptions::Antigravity(_)))
            .expect("antigravity builtin");

        if let ProviderOptions::Antigravity(ref mut opts) = antigravity.options {
            opts.debug_log = true;
        }

        let log_dir = PathBuf::from("/tmp/nmt-logs");

        let log_path = resolve_provider_debug_log_path(Some(&log_dir), &antigravity, 12345)
            .expect("debug log path");

        assert_eq!(log_path, log_dir.join("antigravity-12345.log"));

        let launch = build_acp_launch_config(&ClientSpawnRequest {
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
        })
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

        let generic_launch = build_acp_launch_config(&ClientSpawnRequest {
            provider: generic_acp,
            cwd: PathBuf::from("/tmp/repo"),
            additional_dirs: vec!["/tmp/shared-lib".to_string()],
            env_overrides: BTreeMap::new(),
            unset_env: vec!["SECRET_KEY".to_string()],
            mcp_servers: Vec::new(),
            mcp_bridge_binary: None,
            debug_log_path: None,
        })
        .expect("build generic acp launch config");

        assert_eq!(generic_launch.unset_env, vec!["SECRET_KEY"]);
        assert_eq!(generic_launch.debug_log_path, None);
        assert!(!generic_launch.args.iter().any(|arg| arg == "--add-dir"));
    }

    #[tokio::test]
    async fn attach_chat_preserves_live_chat_and_lifecycle_state_prunes_cleanly() {
        use nmd_protocol::workspace::WorkspaceConfig;
        use tempfile::TempDir;

        let dir = TempDir::new().expect("temp dir");

        let db = Arc::new(Mutex::new(
            SqliteDatabase::open_in_memory().expect("in-memory sqlite"),
        ));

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
            temporary: false,
            created_at_ms: 1,
            updated_at_ms: 1,
        };

        db.lock().upsert_workspace(&ws, None).expect("insert ws");

        let runtime =
            AppRuntime::start(AppRuntimeConfig::new(Arc::clone(&db), blobs, html_renders))
                .await
                .expect("start runtime");

        let claude_provider = runtime
            .ensure_default_providers()
            .expect("seed default providers")
            .into_iter()
            .find(|p| p.kind() == ProviderKind::Claude)
            .expect("claude builtin");

        let record = runtime
            .create_local_chat(
                &ws.id,
                &claude_provider,
                ws.root_path.clone(),
                Some("Lifecycle Test".to_string()),
            )
            .expect("create local chat");

        let chat_id = record.chat_id.clone();

        // 1. attach_chat inserts dormant once; second attach returns the same ActiveChat instance.
        let _ = runtime
            .attach_chat(&chat_id, Some(20))
            .expect("first attach");

        let first_active = runtime.get_active_chat(&chat_id).expect("registered");

        let _ = runtime
            .attach_chat(&chat_id, Some(20))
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
}
