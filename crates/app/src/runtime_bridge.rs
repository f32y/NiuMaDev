//! Single-process bridge connecting the GPUI foreground thread to SQLite storage and
//! the Tokio-hosted `AppRuntime`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{env, fs};

use anyhow::{Context as _, Result, anyhow, bail};
use gpui::{App, AsyncApp};
use gpui_tokio::Tokio;
use nmd_chat_ui::{ImageByteLoader, ImageSourceRef, LoadedImageBytes, read_local_image_file};
use nmd_protocol::chat::{
    ArtifactStatus, BackgroundTask, BackgroundTaskOutputChannel, BackgroundTaskOutputChunk,
    BackgroundTaskOutputSnapshot, BackgroundTaskStatus, BlobRef, ChatBackendMeta, ChatConfigOption,
    ChatPatch, ChatPhase, ChatSnapshot, ConversationOutline, FileReference, RewindCapabilities,
    RewindScope, SlashCommand, SubagentStopOutcome, SubagentViewSnapshot, TranscriptItem,
    ViewCursor, ViewSlots, derive_last_model_activity_at_ms,
};
use nmd_protocol::error::DomainErrorCode;
use nmd_protocol::id::{
    BackgroundTaskId, ChatId, DeviceId, ExternalChatId, McpServerId, ProviderId, SubagentId,
    TerminalId, ThemeId, WorkspaceId,
};
use nmd_protocol::mcp::{McpServerApproval, McpServerConfig, McpTransportConfig};
use nmd_protocol::path::{local_path_to_native_path_buf, normalize_local_path};
use nmd_protocol::provider::{
    DiscoveredProviderModel, ModelThoughtLevelsPolicy, ProviderConfig, ProviderEnvVar,
    ProviderStatusSnapshot, ProviderStatusState,
};
use nmd_protocol::remote::{RemoteActivePairing, RemoteHostConfigPatch, RemoteHostStatus};
use nmd_protocol::state::{
    AppPreferencesPatch, DesktopUiStatePatch, PatchedAppState, PersistedAppState,
    PersistedWindowBounds,
};
use nmd_protocol::terminal::TerminalRecord;
use nmd_protocol::theme::CustomThemeFile;
use nmd_protocol::trust::{
    RepoScriptApprovalMode, RepoScriptFileDigest, WorkspaceTrustApproveResult,
    WorkspaceTrustPrepareResult,
};
use nmd_protocol::workspace::{
    ChatKind, ChatLifecycle, ExternalChatBatchImportFailure, ExternalChatBatchImportOutcome,
    ExternalChatCandidate, ExternalChatImportOutcome, ExternalChatPreview, ExternalChatSource,
    ExternalChatSyncStatus, WorkspaceConfig, WorkspaceGitBranch,
};
use nmd_remote::RemoteHostService;
use nmd_runtime::acp::subagent_loader::{is_valid_antigravity_id, resolve_antigravity_roots};
use nmd_runtime::active_chat::{
    ActiveChat, RewindRuntimeOutcome, dismiss_superseded_artifact_reviews,
};
use nmd_runtime::agent_client::{
    PermissionDecision, QuestionDecision, UrlDecision, normalize_chat_title,
};
use nmd_runtime::app_runtime::{
    AgentClientFactory, AppRuntime, AppRuntimeConfig, ResumeChatRequest, RewindRuntimeRequest,
    default_builtin_providers, fork_local_chat_in_db, rename_chat_in_db,
};
use nmd_runtime::builtin_mcp::discover_mcp_bridge_binary;
use nmd_runtime::error::RuntimeError;
use nmd_runtime::external_sessions::jsonl::read_file_watermark;
use nmd_runtime::external_sessions::{
    DEFAULT_MAX_FILES_PER_SOURCE, ExternalScanRootsOverride, build_local_activity_sync_status,
    commit_external_scan_cache_updates, dismiss_chat_external_sync, hydrate_external_chat_file,
    import_external_chat_into_db, inspect_chat_external_sync, load_external_scan_db_snapshot,
    merge_remote_external_chats, preview_external_chat_file, run_parallel_external_disk_scan,
};
use nmd_runtime::login_env::LoginShellEnv;
use nmd_runtime::mcp_approvals::McpApprovalStore;
use nmd_runtime::metrics_tracker::parse_cached_turn_metrics;
use nmd_runtime::provider_ops::{
    OnboardingHarnessCandidate, PendingChatOptions, apply_driver_dir_env, apply_resolved_env,
    detect_onboarding_harnesses as run_detect_onboarding_harnesses, is_provider_runtime_equal,
    normalize_provider_mode_id, resolve_effective_provider_env, resolve_provider_default_mode,
    resolve_saved_model_choice, sanitize_endpoint_for_log,
    verify_provider_draft as run_verify_provider_draft,
};
use nmd_runtime::subagent_coordinator::{
    SubagentStreamHandle, load_dormant_subagent_page, load_dormant_subagent_snapshot,
};
use nmd_runtime::thought_level_memory::{
    ModelThoughtLevelMemory, collect_changed_model_thought_level_slugs,
    did_provider_default_thought_level_change, is_thought_level_option, is_thought_level_option_id,
};
use nmd_runtime::view_publisher::{DEFAULT_COALESCE_MS, DEFAULT_PAGE_SIZE};
use nmd_runtime::workspace::{
    DiscoveredExternalMcp, GitBranchReader, McpImportConflictStrategy, McpImportReport,
    ParsedMcpImport, WORKSPACE_PRETRUST_TARGET_KEY, WorkspaceFileIndex, WorkspaceFileSearchResult,
    WorkspaceTrustEnvOptions, approve_workspace_scripts_and_pre_trust,
    discover_external_mcp_configs, import_mcp_servers_into_db, prepare_workspace_pre_trust,
    read_git_branch_for_dir, resolve_agent_trust_preset, should_pre_trust_workspace,
    sort_mcp_servers, validate_mcp_http_url,
};
use nmd_storage::blob_store::{BlobPruneResult, BlobStore, BlobStoreStats};
use nmd_storage::database::SqliteDatabase;
use nmd_storage::database::workspaces::TemporaryWorkspacePurge;
use nmd_storage::html_render_store::HtmlRenderStore;
use nmd_storage::records::{
    ChatDeleteOptions, ChatListFilter, ChatRecord, ChatRecordPatch, RepoScriptTrustRecord,
    StorageStats, TranscriptPage, TranscriptSliceFilter,
};
use nmd_storage::secret_cipher::{
    PROVIDER_CUSTOM_API_KEY_SECRET_NAME, SecretCipher, SecretScope, load_or_create_secret_key,
    prepare_custom_api_for_storage, prepare_env_vars_for_storage, redact_custom_api_for_client,
    redact_env_vars_for_client,
};
use nmd_storage::theme_store::{ThemeDeleteResult, ThemeImportResult, ThemeStore};
use nmd_terminal::TerminalRuntimeRegistry;
use parking_lot::Mutex;
use tokio::net::TcpStream;
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{Mutex as AsyncMutex, broadcast};
use tokio::time::timeout;
use tracing::{debug, warn};
use uuid::Uuid;

pub const DEFAULT_HISTORY_TAIL_SIZE: usize = 100;
pub const HISTORY_PAGE_SIZE: usize = 200;

/// Structured error returned by prompt submission and authentication reconnect actions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptActionError {
    pub message: String,
    pub is_auth_required: bool,
}

impl PromptActionError {
    pub fn from_runtime(error: RuntimeError) -> Self {
        Self {
            is_auth_required: error.code() == DomainErrorCode::AuthRequired,
            message: error.user_message(),
        }
    }

    pub fn generic(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            is_auth_required: false,
        }
    }
}

/// Result of attaching a conversation view to either a live `AppRuntime` broadcast stream or an
/// immediate SQLite snapshot before runtime startup finishes.
pub enum AttachedChat {
    Live {
        snapshot: ChatSnapshot,
        patches_rx: broadcast::Receiver<ChatPatch>,
    },
    OfflineSnapshot(ChatSnapshot),
}

/// Attached live or dormant read-only subagent stream held by `SubagentSheet`.
pub struct OpenedSubagent {
    pub snapshot: SubagentViewSnapshot,
    pub handle: SubagentStreamHandle,
}

/// Initial persisted desktop state hydrated synchronously on startup before the first frame.
#[derive(Clone, Debug)]
pub struct HydratedShellState {
    pub workspaces: Vec<WorkspaceConfig>,
    pub providers: Vec<ProviderConfig>,
    pub global_env: Vec<ProviderEnvVar>,
    pub provider_model_caches: BTreeMap<ProviderId, Vec<DiscoveredProviderModel>>,
    pub chats: Vec<ChatRecord>,
    pub terminals: Vec<TerminalRecord>,
    pub persisted_app_state: PersistedAppState,
    pub custom_themes: Vec<CustomThemeFile>,
    pub mcp_servers: Vec<McpServerConfig>,
    pub repo_script_trusts: Vec<RepoScriptTrustRecord>,
}

/// Combined SQLite, blob store, and terminal diagnostics shown in Settings -> Diagnostics.
#[derive(Clone, Debug)]
pub struct StorageDiagnosticsSnapshot {
    pub db: StorageStats,
    pub blobs: BlobStoreStats,
    pub active_terminal_ptys: usize,
    pub terminal_blocks_bytes: usize,
}

/// Result of probing an MCP server's executable path or HTTP/SSE endpoint reachability.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpVerifyOutcome {
    pub ok: bool,
    pub detail: String,
    pub latency_ms: u64,
}

type WorkspaceCommandsCache = HashMap<(ProviderId, WorkspaceId), Vec<SlashCommand>>;

struct RuntimeBridgeInner {
    data_dir: Option<PathBuf>,
    trust_agent_home: Option<PathBuf>,
    db: Arc<Mutex<SqliteDatabase>>,
    blobs: Arc<BlobStore>,
    html_renders: Arc<HtmlRenderStore>,
    themes: Arc<ThemeStore>,
    cipher: Arc<SecretCipher>,
    file_index: Arc<WorkspaceFileIndex>,
    git_branch: GitBranchReader,
    client_factory: Option<Arc<dyn AgentClientFactory>>,
    runtime: Mutex<Option<Arc<AppRuntime>>>,
    runtime_error: Mutex<Option<String>>,
    terminal_registry: Mutex<Option<Arc<TerminalRuntimeRegistry>>>,
    remote_host: Mutex<Option<RemoteHostService>>,
    pending_options: Arc<Mutex<HashMap<ChatId, PendingChatOptions>>>,
    pending_warm_chats: Mutex<HashSet<ChatId>>,
    chat_start_locks: Arc<Mutex<HashMap<ChatId, Arc<AsyncMutex<()>>>>>,
    provider_option_templates: Arc<Mutex<HashMap<ProviderId, Vec<ChatConfigOption>>>>,
    workspace_commands_cache: Arc<Mutex<WorkspaceCommandsCache>>,
    thought_level_memory: Arc<Mutex<ModelThoughtLevelMemory>>,
    mcp_approvals: Arc<Mutex<McpApprovalStore>>,
    desired_coalesce_ms: AtomicU64,
    external_scan_roots_override: Arc<Mutex<Option<ExternalScanRootsOverride>>>,
    #[cfg(test)]
    onboarding_candidates_override: Arc<Mutex<Option<Vec<OnboardingHarnessCandidate>>>>,
}

/// Shared handle to persisted storage and the lazily started async `AppRuntime`.
#[derive(Clone)]
pub struct RuntimeBridge {
    inner: Arc<RuntimeBridgeInner>,
}

impl RuntimeBridge {
    /// Opens persistent desktop storage at the default platform data directory (or `NMT_DATA_DIR`).
    pub fn open_default() -> Result<Self> {
        let data_dir = resolve_data_dir();

        Self::open_at(data_dir)
    }

    /// Opens persistent SQLite, blob, and HTML render storage inside `data_dir`.
    pub fn open_at(data_dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&data_dir)
            .with_context(|| format!("failed to create data directory {}", data_dir.display()))?;

        let db_path = data_dir.join("niumadev.sqlite");

        let db = SqliteDatabase::open(&db_path)
            .with_context(|| format!("failed to open SQLite database {}", db_path.display()))?;

        let blobs = BlobStore::open(data_dir.join("blobs"))
            .context("failed to open blob store directory")?;

        let html_renders = HtmlRenderStore::open(data_dir.join("html-renders"))
            .context("failed to open html render store directory")?;

        let themes = ThemeStore::open(data_dir.join("themes"));

        let secret_key = load_or_create_secret_key(&data_dir.join("secret.key"))
            .context("failed to load or create secret encryption key")?;

        let cipher = Arc::new(SecretCipher::new(&secret_key));

        Self::from_parts(
            Some(data_dir),
            None,
            db,
            blobs,
            html_renders,
            themes,
            cipher,
            None,
        )
    }

    /// Opens an in-memory SQLite database backed by `scratch_dir` for fast isolated tests.
    pub fn open_in_memory(scratch_dir: &Path) -> Result<Self> {
        Self::open_in_memory_with_factory(scratch_dir, None)
    }

    /// Opens an in-memory SQLite database with a custom `AgentClientFactory` for end-to-end tests.
    pub fn open_in_memory_with_factory(
        scratch_dir: &Path,
        client_factory: Option<Arc<dyn AgentClientFactory>>,
    ) -> Result<Self> {
        fs::create_dir_all(scratch_dir)?;

        let db = SqliteDatabase::open_in_memory().context("failed to open in-memory SQLite")?;
        let blobs = BlobStore::open(scratch_dir.join("blobs"))?;
        let html_renders = HtmlRenderStore::open(scratch_dir.join("html-renders"))?;
        let themes = ThemeStore::open(scratch_dir.join("themes"));
        let cipher = Arc::new(SecretCipher::ephemeral());
        let trust_agent_home = Some(scratch_dir.join("agent-home"));

        Self::from_parts(
            None,
            trust_agent_home,
            db,
            blobs,
            html_renders,
            themes,
            cipher,
            client_factory,
        )
    }

    #[cfg(test)]
    pub(crate) fn db_for_test(&self) -> Arc<Mutex<SqliteDatabase>> {
        Arc::clone(&self.inner.db)
    }

    #[allow(clippy::too_many_arguments)]
    fn from_parts(
        data_dir: Option<PathBuf>,
        trust_agent_home: Option<PathBuf>,
        db: SqliteDatabase,
        blobs: BlobStore,
        html_renders: HtmlRenderStore,
        themes: ThemeStore,
        cipher: Arc<SecretCipher>,
        client_factory: Option<Arc<dyn AgentClientFactory>>,
    ) -> Result<Self> {
        seed_default_providers_if_empty(&db)?;

        let mcp_approvals = Arc::new(Mutex::new(McpApprovalStore::load_from_db(&db)));

        Ok(Self {
            inner: Arc::new(RuntimeBridgeInner {
                data_dir,
                trust_agent_home,
                db: Arc::new(Mutex::new(db)),
                blobs: Arc::new(blobs),
                html_renders: Arc::new(html_renders),
                themes: Arc::new(themes),
                cipher,
                file_index: Arc::new(WorkspaceFileIndex::default()),
                git_branch: GitBranchReader::new(),
                client_factory,
                runtime: Mutex::new(None),
                runtime_error: Mutex::new(None),
                terminal_registry: Mutex::new(None),
                remote_host: Mutex::new(None),
                pending_options: Arc::new(Mutex::new(HashMap::new())),
                pending_warm_chats: Mutex::new(HashSet::new()),
                chat_start_locks: Arc::new(Mutex::new(HashMap::new())),
                provider_option_templates: Arc::new(Mutex::new(HashMap::new())),
                workspace_commands_cache: Arc::new(Mutex::new(HashMap::new())),
                thought_level_memory: Arc::new(Mutex::new(ModelThoughtLevelMemory::new())),
                mcp_approvals,
                desired_coalesce_ms: AtomicU64::new(DEFAULT_COALESCE_MS),
                external_scan_roots_override: Arc::new(Mutex::new(None)),
                #[cfg(test)]
                onboarding_candidates_override: Arc::new(Mutex::new(None)),
            }),
        })
    }

    pub fn data_dir(&self) -> Option<&Path> {
        self.inner.data_dir.as_deref()
    }

    pub fn runtime(&self) -> Option<Arc<AppRuntime>> {
        self.inner.runtime.lock().clone()
    }

    pub fn remote_host(&self) -> Option<RemoteHostService> {
        self.inner.remote_host.lock().clone()
    }

    pub fn remote_host_status(&self) -> Option<RemoteHostStatus> {
        self.remote_host().map(|host| host.status())
    }

    pub fn update_remote_config(
        &self,
        patch: RemoteHostConfigPatch,
        cx: &mut App,
        on_finished: impl FnOnce(Result<RemoteHostStatus, String>, &mut AsyncApp) + 'static,
    ) {
        let Some(host) = self.remote_host() else {
            cx.spawn(async move |cx| {
                on_finished(Err("Remote host is still starting".to_string()), cx);
            })
            .detach();

            return;
        };

        let task = Tokio::spawn(cx, async move {
            host.update_config(patch)
                .await
                .map_err(|err| err.to_string())
        });

        cx.spawn(async move |cx| {
            let outcome = match task.await {
                Ok(res) => res,
                Err(err) => Err(format!("Tokio task error: {err}")),
            };

            on_finished(outcome, cx);
        })
        .detach();
    }

    pub fn start_remote_pairing(&self) -> Result<RemoteActivePairing, String> {
        let host = self
            .remote_host()
            .ok_or_else(|| "Remote host is still starting".to_string())?;

        host.start_pairing().map_err(|err| err.to_string())
    }

    pub fn cancel_remote_pairing(&self) {
        if let Some(host) = self.remote_host() {
            host.cancel_pairing();
        }
    }

    pub fn revoke_remote_device(&self, device_id: &DeviceId) -> Result<bool, String> {
        let host = self
            .remote_host()
            .ok_or_else(|| "Remote host is still starting".to_string())?;

        host.revoke_device(device_id).map_err(|err| err.to_string())
    }

    pub fn desired_stream_coalesce_ms(&self) -> u64 {
        self.inner.desired_coalesce_ms.load(Ordering::Relaxed)
    }

    /// Updates the backend streaming coalesce interval for active and newly attached chats.
    pub fn set_stream_coalesce_ms(&self, coalesce_ms: u64) {
        self.inner
            .desired_coalesce_ms
            .store(coalesce_ms, Ordering::Relaxed);

        if let Some(runtime) = self.runtime() {
            runtime.set_stream_coalesce_ms(coalesce_ms);
        }
    }

    pub fn runtime_error(&self) -> Option<String> {
        self.inner.runtime_error.lock().clone()
    }

    pub fn file_index(&self) -> &WorkspaceFileIndex {
        &self.inner.file_index
    }

    pub fn blob_store(&self) -> &Arc<BlobStore> {
        &self.inner.blobs
    }

    pub fn image_byte_loader(&self) -> ImageByteLoader {
        let blobs = Arc::clone(&self.inner.blobs);

        Arc::new(move |source| match source {
            ImageSourceRef::Blob { blob_id, .. } => {
                let stored = blobs
                    .get(blob_id)
                    .ok_or_else(|| format!("Image blob {} not found", blob_id.as_str()))?;

                Ok(LoadedImageBytes {
                    bytes: stored.bytes,
                    media_type: Some(stored.reference.media_type),
                    reveal_path: blobs.blob_path(blob_id),
                })
            }
            ImageSourceRef::LocalFile { path } => read_local_image_file(Path::new(path.as_ref())),
            ImageSourceRef::DataUri { .. } => {
                Err("Data URIs are decoded directly by the image cache".to_string())
            }
        })
    }

    pub fn store_image_blob(&self, bytes: &[u8], media_type: &str) -> Result<BlobRef> {
        Ok(self.inner.blobs.put(bytes, media_type)?)
    }

    /// Searches indexed workspace files asynchronously via Tokio and relays results back to GPUI.
    pub fn search_workspace_files(
        &self,
        workspace: WorkspaceConfig,
        query: String,
        limit: usize,
        cx: &mut App,
        on_result: impl FnOnce(WorkspaceFileSearchResult, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.runtime();
        let fallback_index = Arc::clone(&self.inner.file_index);

        let tokio_task = gpui_tokio::Tokio::spawn(cx, async move {
            if let Some(runtime) = runtime {
                runtime.file_index().search(&workspace, &query, limit).await
            } else {
                fallback_index.search(&workspace, &query, limit).await
            }
        });

        cx.spawn(async move |cx| {
            let result = tokio_task.await.unwrap_or(WorkspaceFileSearchResult {
                files: Vec::new(),
                truncated: false,
            });

            on_result(result, cx);
        })
        .detach();
    }

    /// Resolves a filesystem path into a workspace-relative `FileReference` off the UI thread.
    pub fn resolve_workspace_file_ref(
        &self,
        workspace: WorkspaceConfig,
        raw_path: String,
        cx: &mut App,
        on_result: impl FnOnce(Option<FileReference>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.runtime();
        let fallback_index = Arc::clone(&self.inner.file_index);

        let tokio_task = gpui_tokio::Tokio::spawn(cx, async move {
            if let Some(runtime) = runtime {
                runtime
                    .file_index()
                    .resolve_file_ref(&workspace, &raw_path)
                    .await
            } else {
                fallback_index.resolve_file_ref(&workspace, &raw_path).await
            }
        });

        cx.spawn(async move |cx| {
            let resolved = tokio_task.await.ok().flatten();

            on_result(resolved, cx);
        })
        .detach();
    }

    pub fn git_branch(&self) -> &GitBranchReader {
        &self.inner.git_branch
    }

    /// Starts `AppRuntime` on the background Tokio executor without blocking initial window paint.
    pub fn boot_async_runtime(
        &self,
        cx: &mut App,
        on_finished: impl FnOnce(Result<(), String>, &mut AsyncApp) + 'static,
    ) {
        let bridge = self.clone();

        let mut config = AppRuntimeConfig::new(
            Arc::clone(&self.inner.db),
            Arc::clone(&self.inner.blobs),
            Arc::clone(&self.inner.html_renders),
        );

        config.cipher = Arc::clone(&self.inner.cipher);
        config.client_factory = self.inner.client_factory.clone();
        config.coalesce_ms = self.inner.desired_coalesce_ms.load(Ordering::Relaxed);
        config.mcp_bridge_binary = discover_mcp_bridge_binary();
        config.thought_level_memory = Some(Arc::clone(&self.inner.thought_level_memory));
        config.mcp_approvals = Some(Arc::clone(&self.inner.mcp_approvals));
        config.debug_log_dir = self.inner.data_dir.as_ref().map(|dir| dir.join("logs"));

        let in_memory_mode = self.inner.data_dir.is_none();

        let tokio_task = gpui_tokio::Tokio::spawn(cx, async move {
            let runtime = AppRuntime::start(config).await?;

            let remote_host = if in_memory_mode {
                RemoteHostService::start_with_options(
                    Arc::clone(&runtime),
                    env!("CARGO_PKG_VERSION").to_string(),
                    Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                    false,
                )
                .await
                .ok()
            } else {
                RemoteHostService::start(
                    Arc::clone(&runtime),
                    env!("CARGO_PKG_VERSION").to_string(),
                )
                .await
                .ok()
            };

            Ok::<_, RuntimeError>((runtime, remote_host))
        });

        cx.spawn(async move |cx| {
            let outcome = match tokio_task.await {
                Ok(Ok((runtime, remote_host))) => {
                    let latest_coalesce_ms =
                        bridge.inner.desired_coalesce_ms.load(Ordering::Relaxed);

                    runtime.set_stream_coalesce_ms(latest_coalesce_ms);

                    *bridge.inner.runtime.lock() = Some(runtime);
                    *bridge.inner.remote_host.lock() = remote_host;
                    *bridge.inner.runtime_error.lock() = None;

                    Ok(())
                }
                Ok(Err(err)) => {
                    let message = err.to_string();

                    *bridge.inner.runtime_error.lock() = Some(message.clone());

                    Err(message)
                }
                Err(err) => {
                    let message = format!("Tokio runtime join error: {err}");

                    *bridge.inner.runtime_error.lock() = Some(message.clone());

                    Err(message)
                }
            };

            on_finished(outcome, cx);
        })
        .detach();
    }

    pub fn hydrate_initial_state(&self) -> Result<HydratedShellState> {
        // Purge any temporary workspaces left behind by an earlier crash or forced exit before
        // hydrating the shell state so ephemeral directories never survive across restarts.
        if let Err(err) = self.cleanup_temporary_workspaces() {
            warn!(
                ?err,
                "failed to purge stale temporary workspaces on startup"
            );
        }

        let db = self.inner.db.lock();
        let workspaces = db.list_workspaces()?;

        let mut providers = db.list_providers()?;

        for provider in &mut providers {
            let secrets = db.list_provider_secrets(&provider.id)?;

            provider.env = redact_env_vars_for_client(&provider.env, &secrets);

            let redacted_api =
                redact_custom_api_for_client(provider.options.custom_api(), &secrets);

            provider.options.set_custom_api(redacted_api);
        }

        let raw_global_env = db.get_global_env()?;
        let global_secrets = db.list_global_secrets()?;
        let global_env = redact_env_vars_for_client(&raw_global_env, &global_secrets);
        let provider_model_caches = db.list_provider_model_caches()?;

        let chats = db.list_chats(&ChatListFilter {
            workspace_id: None,
            include_archived: false,
            chat_kind: Some(ChatKind::Main),
            parent_chat_id: None,
        })?;

        let terminals = db.list_terminals()?;
        let persisted_app_state = db.get_persisted_app_state()?;
        let mcp_servers = sort_mcp_servers(&db.list_mcp_servers(&self.inner.cipher)?);
        let repo_script_trusts = db.list_repo_script_trusts(Some(WORKSPACE_PRETRUST_TARGET_KEY))?;

        drop(db);

        let custom_themes = self.inner.themes.list_custom_themes();

        Ok(HydratedShellState {
            workspaces,
            providers,
            global_env,
            provider_model_caches,
            chats,
            terminals,
            persisted_app_state,
            custom_themes,
            mcp_servers,
            repo_script_trusts,
        })
    }

    pub fn load_saved_window_bounds(&self) -> Option<PersistedWindowBounds> {
        self.inner
            .db
            .lock()
            .get_persisted_app_state()
            .ok()
            .and_then(|state| state.desktop_ui.window_bounds)
    }

    pub fn themes_dir(&self) -> PathBuf {
        self.inner.themes.themes_dir().to_path_buf()
    }

    pub fn list_custom_themes(&self) -> Vec<CustomThemeFile> {
        self.inner.themes.list_custom_themes()
    }

    pub fn import_custom_theme(&self, raw_json: &str) -> Result<ThemeImportResult> {
        Ok(self.inner.themes.import_custom_theme(raw_json)?)
    }

    pub fn delete_custom_theme(&self, theme_id: &ThemeId) -> Result<ThemeDeleteResult> {
        Ok(self.inner.themes.delete_custom_theme(theme_id)?)
    }

    pub fn list_repo_script_trusts(&self) -> Result<Vec<RepoScriptTrustRecord>> {
        Ok(self
            .inner
            .db
            .lock()
            .list_repo_script_trusts(Some(WORKSPACE_PRETRUST_TARGET_KEY))?)
    }

    pub fn delete_repo_script_trust(&self, workspace_id: &WorkspaceId) -> Result<bool> {
        Ok(self
            .inner
            .db
            .lock()
            .delete_repo_script_trust(workspace_id, Some(WORKSPACE_PRETRUST_TARGET_KEY))?)
    }

    pub fn list_mcp_servers(&self) -> Result<Vec<McpServerConfig>> {
        Ok(sort_mcp_servers(
            &self.inner.db.lock().list_mcp_servers(&self.inner.cipher)?,
        ))
    }

    pub fn upsert_mcp_server(&self, server: &McpServerConfig) -> Result<()> {
        Ok(self
            .inner
            .db
            .lock()
            .upsert_mcp_server(server, &self.inner.cipher)?)
    }

    pub fn delete_mcp_server(&self, server_id: &McpServerId) -> Result<bool> {
        Ok(self.inner.db.lock().delete_mcp_server(server_id)?)
    }

    pub fn list_always_allowed_mcp_servers(&self) -> Vec<McpServerApproval> {
        self.inner.mcp_approvals.lock().list_approvals()
    }

    pub fn revoke_mcp_server_approval(&self, server_name: &str) -> Result<bool> {
        if let Some(runtime) = self.runtime() {
            return Ok(runtime.revoke_mcp_server_approval(server_name)?);
        }

        let (removed, persisted) = {
            let mut store = self.inner.mcp_approvals.lock();

            let removed = store.revoke_always_allow(server_name);

            (removed, removed.then(|| store.to_persisted()))
        };

        if let Some(persisted) = persisted {
            self.inner
                .db
                .lock()
                .set_mcp_approvals(&persisted, now_ms())?;
        }

        Ok(removed)
    }

    pub fn clear_all_mcp_server_approvals(&self) -> Result<bool> {
        if let Some(runtime) = self.runtime() {
            return Ok(runtime.clear_all_mcp_server_approvals()?);
        }

        let (cleared, persisted) = {
            let mut store = self.inner.mcp_approvals.lock();

            let cleared = store.clear_all();

            (cleared, cleared.then(|| store.to_persisted()))
        };

        if let Some(persisted) = persisted {
            self.inner
                .db
                .lock()
                .set_mcp_approvals(&persisted, now_ms())?;
        }

        Ok(cleared)
    }

    pub fn discover_external_mcp(
        &self,
        workspace: Option<&WorkspaceConfig>,
    ) -> Vec<DiscoveredExternalMcp> {
        let home_dir = env::var_os("HOME")
            .or_else(|| env::var_os("USERPROFILE"))
            .map(PathBuf::from);

        let ws_root = workspace.map(|ws| Path::new(ws.root_path.as_str()));
        let ws_id = workspace.map(|ws| &ws.id);

        discover_external_mcp_configs(home_dir.as_deref(), ws_root, ws_id, now_ms())
    }

    pub fn import_mcp_servers(
        &self,
        incoming: ParsedMcpImport,
        strategy: McpImportConflictStrategy,
    ) -> Result<McpImportReport> {
        let db = self.inner.db.lock();

        Ok(import_mcp_servers_into_db(
            &db,
            &self.inner.cipher,
            incoming,
            strategy,
        )?)
    }

    /// Probes an MCP server's executable path or HTTP/SSE socket reachability off the UI thread.
    pub fn verify_mcp_server(
        &self,
        server: McpServerConfig,
        cx: &mut App,
        on_result: impl FnOnce(McpVerifyOutcome, &mut AsyncApp) + 'static,
    ) {
        let tokio_task = Tokio::spawn(cx, async move { probe_mcp_server(&server).await });

        cx.spawn(async move |cx| {
            let outcome = match tokio_task.await {
                Ok(res) => res,
                Err(err) => McpVerifyOutcome {
                    ok: false,
                    detail: format!("Probe failed: {err}"),
                    latency_ms: 0,
                },
            };

            on_result(outcome, cx);
        })
        .detach();
    }

    pub fn storage_diagnostics_snapshot(&self) -> Result<StorageDiagnosticsSnapshot> {
        let db = self.inner.db.lock().get_storage_stats()?;
        let blobs = self.inner.blobs.get_stats();
        let (active_terminal_ptys, terminal_blocks_bytes) = self.terminal_diagnostics();

        Ok(StorageDiagnosticsSnapshot {
            db,
            blobs,
            active_terminal_ptys,
            terminal_blocks_bytes,
        })
    }

    pub fn terminal_registry(&self) -> Option<Arc<TerminalRuntimeRegistry>> {
        self.inner.terminal_registry.lock().clone()
    }

    /// Lazily creates the process-wide `TerminalRuntimeRegistry` bound to GPUI's Tokio runtime.
    pub fn ensure_terminal_registry(&self, cx: &App) -> Arc<TerminalRuntimeRegistry> {
        self.ensure_terminal_registry_with_handle(Tokio::handle(cx))
    }

    pub fn ensure_terminal_registry_with_handle(
        &self,
        handle: TokioHandle,
    ) -> Arc<TerminalRuntimeRegistry> {
        let mut slot = self.inner.terminal_registry.lock();

        if let Some(existing) = slot.as_ref() {
            return Arc::clone(existing);
        }

        let registry = Arc::new(TerminalRuntimeRegistry::new(handle));

        *slot = Some(Arc::clone(&registry));

        registry
    }

    pub fn terminal_diagnostics(&self) -> (usize, usize) {
        self.inner
            .terminal_registry
            .lock()
            .as_ref()
            .map_or((0, 0), |reg| (reg.active_count(), reg.total_blocks_bytes()))
    }

    pub fn shutdown_all_terminals(&self) {
        if let Some(registry) = self.inner.terminal_registry.lock().as_ref() {
            registry.shutdown_all();
        }
    }

    pub fn upsert_terminal(&self, record: &TerminalRecord) -> Result<()> {
        self.inner.db.lock().upsert_terminal(record)?;

        Ok(())
    }

    pub fn update_terminal_meta(
        &self,
        id: &TerminalId,
        title: &str,
        cwd: &str,
        shell: &str,
    ) -> Result<bool> {
        Ok(self
            .inner
            .db
            .lock()
            .update_terminal_meta(id, title, cwd, shell, now_ms())?)
    }

    pub fn rename_terminal(&self, id: &TerminalId, custom_title: Option<&str>) -> Result<bool> {
        Ok(self
            .inner
            .db
            .lock()
            .rename_terminal(id, custom_title, now_ms())?)
    }

    pub fn set_terminal_hibernated(&self, id: &TerminalId, hibernated: bool) -> Result<bool> {
        Ok(self
            .inner
            .db
            .lock()
            .set_terminal_hibernated(id, hibernated, now_ms())?)
    }

    pub fn set_terminal_drawer_open(&self, id: &TerminalId, open: bool) -> Result<bool> {
        Ok(self
            .inner
            .db
            .lock()
            .set_terminal_drawer_open(id, open, now_ms())?)
    }

    pub fn promote_drawer_to_tab(&self, id: &TerminalId, promoted_at_ms: u64) -> Result<bool> {
        Ok(self
            .inner
            .db
            .lock()
            .promote_drawer_to_tab(id, promoted_at_ms)?)
    }

    pub fn rebind_chat_drawer(&self, from_chat_id: &ChatId, to_chat_id: &ChatId) -> Result<bool> {
        Ok(self
            .inner
            .db
            .lock()
            .rebind_chat_drawer(from_chat_id, to_chat_id, now_ms())?)
    }

    pub fn delete_terminal(&self, id: &TerminalId) -> Result<bool> {
        Ok(self.inner.db.lock().delete_terminal(id)?)
    }

    pub fn clear_transcript_cache(&self) -> Result<usize> {
        Ok(self.inner.db.lock().clear_transcript_cache()?)
    }

    pub fn clear_deleted_tombstones(&self) -> Result<usize> {
        Ok(self.inner.db.lock().clear_deleted_tombstones()?)
    }

    pub fn prune_orphan_blobs(&self) -> Result<BlobPruneResult> {
        let referenced = self.inner.db.lock().list_referenced_blob_ids()?;
        let result = self.inner.blobs.prune_unreferenced(&referenced, 0);

        Ok(result)
    }

    /// Saves a provider configuration with AES-256-GCM secret encryption and returns the redacted
    /// view copy. Invalidates pooled backend processes when runtime settings change.
    pub fn save_provider(&self, submitted: &ProviderConfig, cx: &App) -> Result<ProviderConfig> {
        let now = now_ms();

        let (redacted, runtime_changed, prev_models) = {
            let db = self.inner.db.lock();

            let previous = db
                .list_providers()?
                .into_iter()
                .find(|entry| entry.id == submitted.id);

            let existing_secrets = db.list_provider_secrets(&submitted.id)?;

            let mut prepared = prepare_env_vars_for_storage(
                SecretScope::Provider(submitted.id.as_str()),
                &submitted.env,
                &existing_secrets,
                &self.inner.cipher,
            )?;

            let sanitized_api = prepare_custom_api_for_storage(
                SecretScope::Provider(submitted.id.as_str()),
                submitted.options.custom_api(),
                &existing_secrets,
                &mut prepared.encrypted_secrets,
                &self.inner.cipher,
            )?;

            let mut sanitized = submitted.clone();

            sanitized.env = prepared.sanitized_env;

            sanitized.options.set_custom_api(sanitized_api);

            let runtime_changed = previous
                .as_ref()
                .is_none_or(|prev| !is_provider_runtime_equal(prev, &sanitized))
                || prepared.encrypted_secrets != existing_secrets;

            db.upsert_provider(&sanitized, now)?;
            db.replace_provider_secrets(&submitted.id, &prepared.encrypted_secrets, now)?;

            let custom_api_key_submitted = submitted
                .options
                .custom_api()
                .is_some_and(|api| !api.api_key.trim().is_empty());

            let custom_api_key_stored = prepared
                .encrypted_secrets
                .contains_key(PROVIDER_CUSTOM_API_KEY_SECRET_NAME);

            let custom_models: Vec<&str> = sanitized
                .models
                .as_ref()
                .map(|m| m.custom_models.iter().map(|c| c.slug.as_str()).collect())
                .unwrap_or_default();

            let env_keys: Vec<String> = sanitized
                .env
                .iter()
                .filter(|entry| entry.enabled)
                .map(|entry| {
                    if entry.unset == Some(true) {
                        format!("!{}", entry.name)
                    } else {
                        entry.name.clone()
                    }
                })
                .collect();

            debug!(
                provider_id = sanitized.id.as_str(),
                provider_kind = sanitized.kind().as_str(),
                custom_api_endpoint = %sanitize_endpoint_for_log(sanitized.options.custom_api_endpoint()),
                custom_api_key_submitted,
                custom_api_key_stored,
                default_model = ?sanitized.models.as_ref().and_then(|m| m.default_model.as_deref()),
                custom_models = ?custom_models,
                env_keys = ?env_keys,
                runtime_changed,
                "saved provider configuration"
            );

            let prev_models = previous.and_then(|prev| prev.models);

            let mut redacted = sanitized;

            redacted.env = redact_env_vars_for_client(&redacted.env, &prepared.encrypted_secrets);

            let redacted_api = redact_custom_api_for_client(
                redacted.options.custom_api(),
                &prepared.encrypted_secrets,
            );

            redacted.options.set_custom_api(redacted_api);

            (redacted, runtime_changed, prev_models)
        };

        if let Some(runtime) = self.runtime() {
            runtime.invalidate_thought_level_memory_on_provider_update(
                &redacted.id,
                prev_models.as_ref(),
                redacted.models.as_ref(),
            );

            runtime.sync_provider_mcp_auto_allow(&redacted);
        } else if did_provider_default_thought_level_change(
            prev_models.as_ref(),
            redacted.models.as_ref(),
        ) {
            self.inner
                .thought_level_memory
                .lock()
                .clear_for_provider(&redacted.id);
        } else {
            let changed_slugs = collect_changed_model_thought_level_slugs(
                prev_models.as_ref(),
                redacted.models.as_ref(),
            );

            if !changed_slugs.is_empty() {
                let mut memory = self.inner.thought_level_memory.lock();

                for slug in changed_slugs {
                    memory.clear_for_model(&redacted.id, &slug);
                }
            }
        }

        if runtime_changed && let Some(runtime) = self.runtime() {
            let provider_id = redacted.id.clone();

            gpui_tokio::Tokio::spawn(cx, async move {
                runtime.invalidate_provider_pools(Some(&provider_id)).await;
            })
            .detach();
        }

        Ok(redacted)
    }

    pub fn delete_provider(&self, provider_id: &ProviderId, cx: &App) -> Result<bool> {
        let deleted = {
            let db = self.inner.db.lock();

            if db
                .list_providers()?
                .into_iter()
                .find(|entry| &entry.id == provider_id)
                .is_some_and(|entry| entry.is_builtin)
            {
                bail!("built-in providers cannot be deleted");
            }

            db.delete_provider(provider_id)?
        };

        if deleted && let Some(runtime) = self.runtime() {
            let target = provider_id.clone();

            gpui_tokio::Tokio::spawn(cx, async move {
                runtime.invalidate_provider_pools(Some(&target)).await;
            })
            .detach();
        }

        Ok(deleted)
    }

    pub fn reset_builtin_provider(
        &self,
        provider_id: &ProviderId,
        cx: &App,
    ) -> Result<ProviderConfig> {
        let mut template = default_builtin_providers()
            .into_iter()
            .find(|entry| &entry.id == provider_id)
            .with_context(|| format!("built-in provider '{}' not found", provider_id.as_str()))?;

        let now = now_ms();

        {
            let db = self.inner.db.lock();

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

        if let Some(runtime) = self.runtime() {
            runtime.sync_provider_mcp_auto_allow(&template);

            let target = provider_id.clone();

            gpui_tokio::Tokio::spawn(cx, async move {
                runtime.invalidate_provider_pools(Some(&target)).await;
            })
            .detach();
        }

        Ok(template)
    }

    pub fn set_global_env(
        &self,
        submitted: &[ProviderEnvVar],
        cx: &App,
    ) -> Result<Vec<ProviderEnvVar>> {
        let now = now_ms();

        let redacted = {
            let db = self.inner.db.lock();
            let existing_secrets = db.list_global_secrets()?;

            let prepared = prepare_env_vars_for_storage(
                SecretScope::Global,
                submitted,
                &existing_secrets,
                &self.inner.cipher,
            )?;

            db.set_global_env(&prepared.sanitized_env, now)?;
            db.replace_global_secrets(&prepared.encrypted_secrets, now)?;

            redact_env_vars_for_client(&prepared.sanitized_env, &prepared.encrypted_secrets)
        };

        if let Some(runtime) = self.runtime() {
            gpui_tokio::Tokio::spawn(cx, async move {
                runtime.invalidate_provider_pools(None).await;
            })
            .detach();
        }

        Ok(redacted)
    }

    /// Verifies a saved or unsaved provider draft CLI on Tokio and relays the status snapshot.
    pub fn verify_provider_draft(
        &self,
        draft: ProviderConfig,
        cx: &mut App,
        on_result: impl FnOnce(ProviderStatusSnapshot, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.runtime();
        let db = Arc::clone(&self.inner.db);
        let cipher = Arc::clone(&self.inner.cipher);
        let fallback_id = draft.id.clone();

        let tokio_task = gpui_tokio::Tokio::spawn(cx, async move {
            if let Some(runtime) = runtime
                && let Ok(snap) = runtime.verify_provider_draft(&draft).await
            {
                return snap;
            }

            let (provider_secrets, global_env, global_secrets) = {
                let guard = db.lock();

                (
                    guard.list_provider_secrets(&draft.id).unwrap_or_default(),
                    guard.get_global_env().unwrap_or_default(),
                    guard.list_global_secrets().unwrap_or_default(),
                )
            };

            run_verify_provider_draft(
                &draft,
                &provider_secrets,
                &global_env,
                &global_secrets,
                &cipher,
                true,
            )
            .await
        });

        cx.spawn(async move |cx| {
            let snapshot = tokio_task
                .await
                .unwrap_or_else(|err| ProviderStatusSnapshot {
                    provider_id: fallback_id,
                    status: ProviderStatusState::Error,
                    installed: false,
                    resolved_path: None,
                    version: None,
                    checked_at_ms: now_ms(),
                    error: Some(format!("Verification failed: {err}")),
                    discovered_models: None,
                });

            on_result(snapshot, cx);
        })
        .detach();
    }

    #[cfg(test)]
    pub fn set_onboarding_candidates_override(
        &self,
        candidates: Option<Vec<OnboardingHarnessCandidate>>,
    ) {
        *self.inner.onboarding_candidates_override.lock() = candidates;
    }

    /// Concurrently detects all configured providers (ignoring `enabled = false`) plus any
    /// installed unconfigured `ACP_PRESETS` for the onboarding wizard.
    pub fn detect_onboarding_harnesses(
        &self,
        cx: &mut App,
        on_result: impl FnOnce(Vec<OnboardingHarnessCandidate>, &mut AsyncApp) + 'static,
    ) {
        #[cfg(test)]
        if let Some(overridden) = self.inner.onboarding_candidates_override.lock().clone() {
            cx.spawn(async move |cx| {
                on_result(overridden, cx);
            })
            .detach();

            return;
        }

        let db = Arc::clone(&self.inner.db);
        let cipher = Arc::clone(&self.inner.cipher);

        let tokio_task = gpui_tokio::Tokio::spawn(cx, async move {
            let (providers, secrets_by_provider, global_env, global_secrets) = {
                let guard = db.lock();
                let providers = guard.list_providers().unwrap_or_default();
                let global_env = guard.get_global_env().unwrap_or_default();
                let global_secrets = guard.list_global_secrets().unwrap_or_default();

                let mut secrets_by_provider = BTreeMap::new();

                for provider in &providers {
                    let secrets = guard
                        .list_provider_secrets(&provider.id)
                        .unwrap_or_default();

                    secrets_by_provider.insert(provider.id.clone(), secrets);
                }

                (providers, secrets_by_provider, global_env, global_secrets)
            };

            run_detect_onboarding_harnesses(
                providers,
                secrets_by_provider,
                global_env,
                global_secrets,
                cipher,
            )
            .await
        });

        cx.spawn(async move |cx| {
            let candidates = tokio_task.await.unwrap_or_default();

            on_result(candidates, cx);
        })
        .detach();
    }

    /// Probes all configured providers concurrently on Tokio for CLI availability and version.
    pub fn probe_all_providers(
        &self,
        cx: &mut App,
        on_result: impl FnOnce(Vec<ProviderStatusSnapshot>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.runtime();
        let db = Arc::clone(&self.inner.db);
        let cipher = Arc::clone(&self.inner.cipher);

        let tokio_task = gpui_tokio::Tokio::spawn(cx, async move {
            if let Some(runtime) = runtime
                && let Ok(snaps) = runtime.probe_all_providers().await
            {
                return snaps;
            }

            let (providers, global_env, global_secrets, mut model_caches, secrets_by_provider) = {
                let guard = db.lock();
                let providers = guard.list_providers().unwrap_or_default();
                let global_env = guard.get_global_env().unwrap_or_default();

                let global_secrets = guard.list_global_secrets().unwrap_or_default();

                let model_caches = guard.list_provider_model_caches().unwrap_or_default();

                let mut secrets_by_provider = BTreeMap::new();

                for provider in &providers {
                    let secrets = guard
                        .list_provider_secrets(&provider.id)
                        .unwrap_or_default();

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
                let cipher_clone = Arc::clone(&cipher);
                let cached = model_caches.remove(&provider.id);

                handles.push(tokio::spawn(async move {
                    let mut snap = run_verify_provider_draft(
                        &provider,
                        &provider_secrets,
                        &global_env_clone,
                        &global_secrets_clone,
                        &cipher_clone,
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

            snapshots
        });

        cx.spawn(async move |cx| {
            let snapshots = tokio_task.await.unwrap_or_default();

            on_result(snapshots, cx);
        })
        .detach();
    }

    /// Probes one saved provider on Tokio for CLI availability and version.
    pub fn probe_provider(
        &self,
        provider_id: ProviderId,
        cx: &mut App,
        on_result: impl FnOnce(Option<ProviderStatusSnapshot>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.runtime();
        let db = Arc::clone(&self.inner.db);
        let cipher = Arc::clone(&self.inner.cipher);

        let tokio_task = gpui_tokio::Tokio::spawn(cx, async move {
            if let Some(runtime) = runtime {
                return runtime.probe_provider(&provider_id).await.ok();
            }

            let (provider, provider_secrets, global_env, global_secrets, cached) = {
                let guard = db.lock();

                let provider = guard
                    .list_providers()
                    .ok()?
                    .into_iter()
                    .find(|entry| entry.id == provider_id)?;

                let provider_secrets = guard
                    .list_provider_secrets(&provider_id)
                    .unwrap_or_default();

                let global_env = guard.get_global_env().unwrap_or_default();

                let global_secrets = guard.list_global_secrets().unwrap_or_default();

                let cached = guard
                    .list_provider_model_caches()
                    .ok()
                    .and_then(|mut map| map.remove(&provider_id));

                (
                    provider,
                    provider_secrets,
                    global_env,
                    global_secrets,
                    cached,
                )
            };

            let mut snap = run_verify_provider_draft(
                &provider,
                &provider_secrets,
                &global_env,
                &global_secrets,
                &cipher,
                false,
            )
            .await;

            snap.discovered_models = cached;

            Some(snap)
        });

        cx.spawn(async move |cx| {
            let snapshot = tokio_task.await.ok().flatten();

            on_result(snapshot, cx);
        })
        .detach();
    }

    /// Discovers live models for a provider via the Tokio runtime and caches them in SQLite.
    pub fn refresh_provider_models(
        &self,
        provider_id: ProviderId,
        cx: &mut App,
        on_result: impl FnOnce(Result<Vec<DiscoveredProviderModel>, String>, &mut AsyncApp) + 'static,
    ) {
        let Some(runtime) = self.runtime() else {
            cx.spawn(async move |cx| {
                on_result(Err("Runtime is still starting".to_string()), cx);
            })
            .detach();

            return;
        };

        let tokio_task = gpui_tokio::Tokio::spawn(cx, async move {
            runtime
                .refresh_provider_models(&provider_id)
                .await
                .map_err(|err| err.to_string())
        });

        cx.spawn(async move |cx| {
            let outcome = match tokio_task.await {
                Ok(result) => result,
                Err(err) => Err(format!("Model discovery failed: {err}")),
            };

            on_result(outcome, cx);
        })
        .detach();
    }

    pub fn upsert_workspace(&self, workspace: &WorkspaceConfig) -> Result<()> {
        self.inner.db.lock().upsert_workspace(workspace, None)?;
        self.inner.file_index.invalidate(Some(&workspace.id));

        if let Some(runtime) = self.runtime() {
            runtime.file_index().invalidate(Some(&workspace.id));
        }

        Ok(())
    }

    pub fn delete_workspace(&self, workspace_id: &WorkspaceId) -> Result<Vec<ChatId>> {
        self.inner.file_index.invalidate(Some(workspace_id));

        if let Some(runtime) = self.runtime() {
            runtime.file_index().invalidate(Some(workspace_id));
        }

        Ok(self.inner.db.lock().delete_workspace(workspace_id)?)
    }

    pub fn activate_workspace(
        &self,
        workspace_id: &WorkspaceId,
        updated_at_ms: u64,
    ) -> Result<bool> {
        Ok(self
            .inner
            .db
            .lock()
            .set_workspace_temporary(workspace_id, false, updated_at_ms)?)
    }

    pub fn cleanup_temporary_workspaces(&self) -> Result<TemporaryWorkspacePurge> {
        let purge = {
            let db = self.inner.db.lock();
            let purge = db.delete_temporary_workspaces()?;

            if !purge.workspace_ids.is_empty() {
                let removed_ws: HashSet<&WorkspaceId> = purge.workspace_ids.iter().collect();
                let removed_chats: HashSet<&ChatId> = purge.chat_ids.iter().collect();
                let removed_terms: HashSet<&TerminalId> = purge.terminal_ids.iter().collect();

                if let Ok(app_state) = db.get_persisted_app_state() {
                    let ui = app_state.desktop_ui;

                    let mut patch = DesktopUiStatePatch::default();
                    let mut changed = false;

                    if ui
                        .active_workspace_id
                        .as_ref()
                        .is_some_and(|id| removed_ws.contains(id))
                    {
                        patch.active_workspace_id = Some(None);
                        changed = true;
                    }

                    if ui
                        .active_chat_id
                        .as_ref()
                        .is_some_and(|id| removed_chats.contains(id))
                    {
                        patch.active_chat_id = Some(None);
                        changed = true;
                    }

                    if ui
                        .active_terminal_id
                        .as_ref()
                        .is_some_and(|id| removed_terms.contains(id))
                    {
                        patch.active_terminal_id = Some(None);
                        changed = true;
                    }

                    let filtered_collapsed: Vec<WorkspaceId> = ui
                        .collapsed_workspace_ids
                        .iter()
                        .filter(|id| !removed_ws.contains(id))
                        .cloned()
                        .collect();

                    if filtered_collapsed.len() != ui.collapsed_workspace_ids.len() {
                        patch.collapsed_workspace_ids = Some(filtered_collapsed);
                        changed = true;
                    }

                    let filtered_tab_order: BTreeMap<WorkspaceId, Vec<String>> = ui
                        .workspace_tab_order
                        .iter()
                        .filter(|(id, _)| !removed_ws.contains(id))
                        .map(|(id, order)| (id.clone(), order.clone()))
                        .collect();

                    if filtered_tab_order.len() != ui.workspace_tab_order.len() {
                        patch.workspace_tab_order = Some(filtered_tab_order);
                        changed = true;
                    }

                    if changed {
                        let _ = db.patch_persisted_app_state(None, Some(patch), now_ms());
                    }
                }
            }

            purge
        };

        if purge.workspace_ids.is_empty() {
            return Ok(purge);
        }

        for workspace_id in &purge.workspace_ids {
            self.inner.file_index.invalidate(Some(workspace_id));

            if let Some(runtime) = self.runtime() {
                runtime.file_index().invalidate(Some(workspace_id));
            }
        }

        if let Some(registry) = self.terminal_registry() {
            for terminal_id in &purge.terminal_ids {
                registry.remove_and_shutdown(terminal_id);
            }
        }

        if !purge.chat_ids.is_empty() {
            let _ = self.prune_orphan_blobs();
        }

        Ok(purge)
    }

    pub fn reorder_workspaces(&self, workspace_ids: &[WorkspaceId]) -> Result<()> {
        Ok(self.inner.db.lock().reorder_workspaces(workspace_ids)?)
    }

    pub fn create_local_chat(
        &self,
        workspace_id: &WorkspaceId,
        provider: &ProviderConfig,
        cwd: String,
        title: Option<String>,
    ) -> Result<ChatRecord> {
        let custom_models: Vec<&str> = provider
            .models
            .as_ref()
            .map(|m| m.custom_models.iter().map(|c| c.slug.as_str()).collect())
            .unwrap_or_default();

        let record = if let Some(runtime) = self.runtime() {
            runtime.create_local_chat(workspace_id, provider, cwd, title)?
        } else {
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

            self.inner.db.lock().upsert_chat(&record)?;

            record
        };

        debug!(
            chat_id = record.chat_id.as_str(),
            provider_id = provider.id.as_str(),
            provider_kind = provider.kind().as_str(),
            default_model = ?provider.models.as_ref().and_then(|m| m.default_model.as_deref()),
            custom_models = ?custom_models,
            custom_api_endpoint = %sanitize_endpoint_for_log(provider.options.custom_api_endpoint()),
            custom_api_key_redacted = provider
                .options
                .custom_api()
                .and_then(|api| api.api_key_redacted)
                .unwrap_or(false),
            "created local chat"
        );

        Ok(record)
    }

    pub fn fork_local_chat(
        &self,
        source_chat_id: &ChatId,
        title: Option<String>,
        up_to_turn: Option<u32>,
    ) -> Result<ChatRecord> {
        if let Some(runtime) = self.runtime() {
            return Ok(runtime.fork_local_chat(source_chat_id, title, up_to_turn)?);
        }

        let db = self.inner.db.lock();

        Ok(fork_local_chat_in_db(
            &db,
            source_chat_id,
            title,
            up_to_turn,
        )?)
    }

    pub fn rename_chat(
        &self,
        chat_id: &ChatId,
        custom_title: Option<&str>,
    ) -> Result<Option<ChatRecord>> {
        if let Some(runtime) = self.runtime() {
            return Ok(runtime.rename_chat(chat_id, custom_title)?);
        }

        let db = self.inner.db.lock();

        Ok(rename_chat_in_db(&db, chat_id, custom_title)?)
    }

    pub fn update_chat_provider(
        &self,
        chat_id: &ChatId,
        provider: &ProviderConfig,
    ) -> Result<Option<ChatRecord>> {
        self.clear_pending_chat_options(chat_id);

        let db = self.inner.db.lock();

        let Some(mut record) = db.get_chat(chat_id)? else {
            return Ok(None);
        };

        record.provider_id = Some(provider.id.clone());
        record.provider_kind = provider.kind();
        record.last_mode_id = None;
        record.last_model_id = None;
        record.last_thought_level = None;
        record.updated_at_ms = now_ms();

        db.upsert_chat(&record)?;

        drop(db);

        if let Some(runtime) = self.runtime() {
            runtime.update_dormant_chat_provider(chat_id, provider.id.clone(), provider.kind());
        }

        Ok(Some(record))
    }

    pub fn delete_chat_record(&self, chat_id: &ChatId, cx: &mut App) -> Result<bool> {
        self.clear_pending_chat_options(chat_id);
        self.inner.pending_warm_chats.lock().remove(chat_id);
        self.inner.chat_start_locks.lock().remove(chat_id);

        if let Some(runtime) = self.runtime() {
            let target = chat_id.clone();

            gpui_tokio::Tokio::handle(cx).spawn(async move {
                let _ = runtime.delete_chat(&target).await;
            });
        }

        Ok(self
            .inner
            .db
            .lock()
            .delete_chat(chat_id, &ChatDeleteOptions::default())?)
    }

    /// Resets an open conversation in place: persists non-empty history as `Closed` (or deletes
    /// empty records), tears down any live agent process, and creates a fresh chat at the same
    /// tab order inheriting mode, model, and thought-level selections.
    pub fn reset_local_chat(
        &self,
        chat_id: &ChatId,
        provider: &ProviderConfig,
        cx: &App,
    ) -> Result<ChatRecord> {
        let old_pending = self.inner.pending_options.lock().remove(chat_id);

        self.inner.chat_start_locks.lock().remove(chat_id);

        let active_chat = self.runtime().and_then(|rt| rt.get_active_chat(chat_id));

        let (live_has_items, live_options) = if let Some(active) = active_chat.as_ref() {
            let item_count = active.transcript_item_count();

            if item_count > 0 {
                active.checkpoint_to_storage();
            }

            (item_count > 0, active.config_options())
        } else {
            (false, Vec::new())
        };

        let now = now_ms();

        let (new_record, inherited_pending) = {
            let db = self.inner.db.lock();

            let Some(old_record) = db.get_chat(chat_id)? else {
                bail!("conversation not found");
            };

            if old_record.chat_kind != ChatKind::Main {
                bail!("cannot reset a side conversation");
            }

            let db_has_items = db
                .get_transcript_tail(chat_id, 1)
                .map(|tail| tail.total_items > 0)
                .unwrap_or(false);

            let has_messages = live_has_items || db_has_items;

            let inherited_mode = old_pending
                .as_ref()
                .and_then(|pending| pending.mode.clone())
                .or_else(|| find_config_option_value(&live_options, "mode"))
                .or_else(|| old_record.last_mode_id.clone());

            let inherited_model = old_pending
                .as_ref()
                .and_then(|pending| {
                    pending
                        .config_options
                        .iter()
                        .find(|(id, _)| id.eq_ignore_ascii_case("model"))
                        .map(|(_, val)| val.clone())
                })
                .or_else(|| find_config_option_value(&live_options, "model"))
                .or_else(|| old_record.last_model_id.clone());

            let inherited_thought = old_pending
                .as_ref()
                .and_then(|pending| {
                    pending
                        .config_options
                        .iter()
                        .find(|(id, _)| {
                            id.eq_ignore_ascii_case("thought_level")
                                || id.eq_ignore_ascii_case("thoughtlevel")
                        })
                        .map(|(_, val)| val.clone())
                })
                .or_else(|| find_config_option_value(&live_options, "thought_level"))
                .or_else(|| old_record.last_thought_level.clone());

            if has_messages {
                db.close_chat_tab(chat_id, now)?;
            } else {
                db.delete_chat(chat_id, &ChatDeleteOptions::default())?;
            }

            let new_chat_id = ChatId::from(Uuid::new_v4().to_string());

            let record = ChatRecord {
                chat_id: new_chat_id.clone(),
                workspace_id: old_record.workspace_id,
                provider_id: Some(provider.id.clone()),
                provider_kind: provider.kind(),
                external_chat_id: ExternalChatId::from(format!("local-{}", new_chat_id.as_str())),
                cwd: old_record.cwd,
                title: String::new(),
                custom_title: None,
                lifecycle: ChatLifecycle::Open,
                hibernated: false,
                chat_kind: ChatKind::Main,
                parent_chat_id: None,
                forked_from_turn: None,
                forked_from_item_id: None,
                pending_handoff_text: None,
                tab_order: old_record.tab_order,
                last_mode_id: inherited_mode.clone(),
                last_model_id: inherited_model.clone(),
                last_thought_level: inherited_thought.clone(),
                usage: None,
                plan: Vec::new(),
                backend_meta: ChatBackendMeta::default(),
                created_at_ms: now,
                updated_at_ms: now,
                archived_at_ms: None,
            };

            db.upsert_chat(&record)?;

            let mut next_pending = PendingChatOptions::default();

            if let Some(mode) = inherited_mode {
                next_pending.set_mode(mode);
            }

            if let Some(model) = inherited_model {
                next_pending.set_config_option("model".to_string(), model);
            }

            if let Some(thought) = inherited_thought {
                next_pending.set_config_option("thought_level".to_string(), thought);
            }

            if let Some(prev) = old_pending {
                for (id, value) in prev.config_options {
                    if !id.eq_ignore_ascii_case("model")
                        && !id.eq_ignore_ascii_case("thought_level")
                        && !id.eq_ignore_ascii_case("thoughtlevel")
                    {
                        next_pending.set_config_option(id, value);
                    }
                }
            }

            (record, next_pending)
        };

        if !inherited_pending.is_empty() {
            self.inner
                .pending_options
                .lock()
                .insert(new_record.chat_id.clone(), inherited_pending);
        }

        if let Some(runtime) = self.runtime() {
            let target = chat_id.clone();

            gpui_tokio::Tokio::handle(cx).spawn(async move {
                // Live transcript items were already checkpointed synchronously above; skip
                // a trailing checkpoint during teardown so dormant chats do not clobber DB state.
                runtime.close_chat_without_db(&target, false).await;
            });
        }

        Ok(new_record)
    }

    pub fn list_workspace_chat_history(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Vec<ChatRecord>> {
        Ok(self.inner.db.lock().list_chats(&ChatListFilter {
            workspace_id: Some(workspace_id.clone()),
            include_archived: true,
            chat_kind: Some(ChatKind::Main),
            parent_chat_id: None,
        })?)
    }

    pub fn reopen_chat_record(&self, chat_id: &ChatId) -> Result<Option<ChatRecord>> {
        Ok(self.inner.db.lock().reopen_chat_tab(chat_id, now_ms())?)
    }

    #[cfg(test)]
    pub fn seed_transcript_for_test(
        &self,
        chat_id: &ChatId,
        items: Vec<TranscriptItem>,
    ) -> Result<()> {
        self.inner.db.lock().replace_transcript(chat_id, &items)?;

        Ok(())
    }

    pub fn close_chat_tab(&self, chat_id: &ChatId, cx: &mut App) -> Result<Option<ChatRecord>> {
        self.clear_pending_chat_options(chat_id);
        self.inner.pending_warm_chats.lock().remove(chat_id);

        if let Some(runtime) = self.runtime() {
            let target = chat_id.clone();

            gpui_tokio::Tokio::handle(cx).spawn(async move {
                runtime.close_chat(&target).await;
            });
        }

        Ok(self.inner.db.lock().close_chat_tab(chat_id, now_ms())?)
    }

    pub fn archive_chat(&self, chat_id: &ChatId, cx: &mut App) -> Result<Option<ChatRecord>> {
        self.clear_pending_chat_options(chat_id);
        self.inner.pending_warm_chats.lock().remove(chat_id);

        if let Some(runtime) = self.runtime() {
            let target = chat_id.clone();

            gpui_tokio::Tokio::handle(cx).spawn(async move {
                runtime.archive_chat(&target).await;
            });
        }

        Ok(self.inner.db.lock().archive_chat(chat_id, now_ms())?)
    }

    pub fn reopen_chat_tab(&self, chat_id: &ChatId) -> Result<Option<ChatRecord>> {
        let patch = ChatRecordPatch {
            lifecycle: Some(ChatLifecycle::Open),
            hibernated: Some(false),
            archived_at_ms: Some(None),
            updated_at_ms: Some(now_ms()),
            ..ChatRecordPatch::default()
        };

        Ok(self.inner.db.lock().update_chat(chat_id, &patch)?)
    }

    pub fn list_workspace_history_chats(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Vec<ChatRecord>> {
        Ok(self.inner.db.lock().list_chats(&ChatListFilter {
            workspace_id: Some(workspace_id.clone()),
            include_archived: true,
            chat_kind: Some(ChatKind::Main),
            parent_chat_id: None,
        })?)
    }

    pub fn hibernate_chat(&self, chat_id: &ChatId, cx: &mut App) {
        self.clear_pending_chat_options(chat_id);
        self.inner.pending_warm_chats.lock().remove(chat_id);

        if let Some(runtime) = self.runtime() {
            let epoch = runtime.begin_hibernate_chat(chat_id);
            let target = chat_id.clone();

            gpui_tokio::Tokio::handle(cx).spawn(async move {
                runtime.finish_hibernate_chat(&target, epoch).await;
            });
        } else {
            let _ = self.inner.db.lock().update_chat(
                chat_id,
                &ChatRecordPatch {
                    hibernated: Some(true),
                    ..ChatRecordPatch::default()
                },
            );
        }
    }

    /// Synchronously clears the persisted hibernation flag and queues a background harness warm-up
    /// to run once the conversation view is attached.
    pub fn mark_chat_resumed(&self, chat_id: &ChatId) {
        if let Some(runtime) = self.runtime() {
            runtime.begin_resume_chat(chat_id);
        } else {
            let _ = self.inner.db.lock().update_chat(
                chat_id,
                &ChatRecordPatch {
                    hibernated: Some(false),
                    ..ChatRecordPatch::default()
                },
            );
        }

        self.inner.pending_warm_chats.lock().insert(chat_id.clone());
    }

    pub fn take_pending_warm_chat(&self, chat_id: &ChatId) -> bool {
        self.inner.pending_warm_chats.lock().remove(chat_id)
    }

    /// Quietly warms up a resumed chat's harness in the background without altering its UI phase
    /// to `Starting`. If the user submits a prompt while warm-up is in flight, `submit_prompt`
    /// shares the same per-chat lifecycle lock and reuses the started process without spawning a
    /// duplicate client.
    pub fn warm_chat(
        &self,
        chat_id: ChatId,
        workspace_id: WorkspaceId,
        cwd: String,
        provider: ProviderConfig,
        cx: &mut App,
        on_result: impl FnOnce(Result<(), PromptActionError>, &mut AsyncApp) + 'static,
    ) {
        if self.inner.client_factory.is_none() && !Path::new(&cwd).is_dir() {
            return;
        }

        let Some(runtime) = self.runtime() else {
            return;
        };

        let db = Arc::clone(&self.inner.db);
        let pending_options_map = Arc::clone(&self.inner.pending_options);
        let template_cache = Arc::clone(&self.inner.provider_option_templates);
        let start_lock = self.chat_start_lock(&chat_id);

        let tokio_task = Tokio::spawn(cx, async move {
            let _start_guard = start_lock.lock().await;

            if runtime
                .get_active_chat(&chat_id)
                .is_some_and(|chat| chat.is_live())
            {
                return Ok(());
            }

            start_or_reconnect_chat(
                &runtime,
                &db,
                &pending_options_map,
                &template_cache,
                &chat_id,
                &workspace_id,
                &provider,
                false,
            )
            .await
            .map(|_| ())
        });

        cx.spawn(async move |cx| {
            let outcome = match tokio_task.await {
                Ok(result) => result,
                Err(err) => Err(PromptActionError::generic(format!(
                    "Warm chat task failed: {err}"
                ))),
            };

            on_result(outcome, cx);
        })
        .detach();
    }

    pub fn thought_level_memory(&self) -> &Arc<Mutex<ModelThoughtLevelMemory>> {
        &self.inner.thought_level_memory
    }

    pub fn record_manual_thought_level(
        &self,
        provider_id: &ProviderId,
        model_slug: &str,
        thought_level: &str,
    ) {
        self.inner
            .thought_level_memory
            .lock()
            .set(provider_id, model_slug, thought_level);
    }

    pub fn pending_chat_options(&self, chat_id: &ChatId) -> Option<PendingChatOptions> {
        self.inner.pending_options.lock().get(chat_id).cloned()
    }

    pub fn queue_pending_mode(&self, chat_id: &ChatId, mode_id: String) {
        self.inner
            .pending_options
            .lock()
            .entry(chat_id.clone())
            .or_default()
            .set_mode(mode_id);
    }

    pub fn queue_pending_config_option(&self, chat_id: &ChatId, config_id: String, value: String) {
        debug!(
            chat_id = chat_id.as_str(),
            config_id = config_id.as_str(),
            value = value.as_str(),
            "queued pre-start config option"
        );

        self.inner
            .pending_options
            .lock()
            .entry(chat_id.clone())
            .or_default()
            .set_config_option(config_id, value);
    }

    pub fn clear_pending_chat_options(&self, chat_id: &ChatId) {
        self.inner.pending_options.lock().remove(chat_id);
    }

    pub fn chat_saved_options(
        &self,
        chat_id: &ChatId,
    ) -> Option<(Option<String>, Option<String>, Option<String>)> {
        let record = self.inner.db.lock().get_chat(chat_id).ok().flatten()?;

        Some((
            record.last_mode_id,
            record.last_model_id,
            record.last_thought_level,
        ))
    }

    fn chat_start_lock(&self, chat_id: &ChatId) -> Arc<AsyncMutex<()>> {
        Arc::clone(
            self.inner
                .chat_start_locks
                .lock()
                .entry(chat_id.clone())
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    pub fn cache_provider_option_template(
        &self,
        provider_id: &ProviderId,
        options: Vec<ChatConfigOption>,
    ) {
        if !options.is_empty() {
            self.inner
                .provider_option_templates
                .lock()
                .insert(provider_id.clone(), options);
        }
    }

    pub fn provider_option_template(
        &self,
        provider_id: &ProviderId,
    ) -> Option<Vec<ChatConfigOption>> {
        self.inner
            .provider_option_templates
            .lock()
            .get(provider_id)
            .cloned()
    }

    pub fn cache_workspace_commands(
        &self,
        provider_id: &ProviderId,
        workspace_id: &WorkspaceId,
        commands: Vec<SlashCommand>,
    ) {
        if !commands.is_empty() {
            self.inner
                .workspace_commands_cache
                .lock()
                .insert((provider_id.clone(), workspace_id.clone()), commands);
        }
    }

    pub fn cached_workspace_commands(
        &self,
        provider_id: &ProviderId,
        workspace_id: &WorkspaceId,
    ) -> Option<Vec<SlashCommand>> {
        self.inner
            .workspace_commands_cache
            .lock()
            .get(&(provider_id.clone(), workspace_id.clone()))
            .cloned()
    }

    pub fn provider_discovered_models(
        &self,
        provider_id: &ProviderId,
    ) -> Vec<DiscoveredProviderModel> {
        self.inner
            .db
            .lock()
            .list_provider_model_caches()
            .ok()
            .and_then(|map| map.get(provider_id).cloned())
            .unwrap_or_default()
    }

    pub fn attach_chat(&self, chat_id: &ChatId, page_size: usize) -> Result<AttachedChat> {
        if let Some(runtime) = self.runtime() {
            let (snapshot, patches_rx) = runtime.attach_chat(chat_id, Some(page_size))?;

            return Ok(AttachedChat::Live {
                snapshot,
                patches_rx,
            });
        }

        let db = self.inner.db.lock();
        let record = db.get_chat(chat_id)?.context("conversation not found")?;

        let mut page = db.get_transcript_tail(chat_id, page_size)?;

        dismiss_superseded_artifact_reviews(&mut page.items);

        let start_index = page.cursor_start_index();
        let end_index = start_index + page.items.len();

        let last_model_activity_at_ms = derive_last_model_activity_at_ms(&page.items);
        let turn_metrics = parse_cached_turn_metrics(&record.backend_meta);

        let subagents = db
            .list_chat_subagents(chat_id)
            .ok()
            .map(|rows| rows.into_iter().map(|rec| rec.summary).collect::<Vec<_>>())
            .filter(|list| !list.is_empty());

        let title = record.effective_title().to_string();

        let snapshot = ChatSnapshot {
            chat_id: record.chat_id,
            cursor: ViewCursor {
                revision: 0,
                start_index,
                end_index,
                total_items: page.total_items,
            },
            items: page.items,
            slots: ViewSlots {
                phase: ChatPhase::Idle,
                title,
                plan: record.plan,
                usage: record.usage,
                turn_metrics,
                last_model_activity_at_ms,
                subagents,
                rewind_capabilities: Some(RewindCapabilities::for_provider_kind(
                    record.provider_kind,
                )),
                ..ViewSlots::default()
            },
        };

        Ok(AttachedChat::OfflineSnapshot(snapshot))
    }

    pub fn patches_since(&self, chat_id: &ChatId, from_revision: u64) -> Option<Vec<ChatPatch>> {
        let runtime = self.runtime()?;
        let active = runtime.get_active_chat(chat_id)?;

        active.patches_since(from_revision)
    }

    pub fn is_chat_live(&self, chat_id: &ChatId) -> bool {
        self.runtime()
            .and_then(|runtime| runtime.get_active_chat(chat_id))
            .is_some_and(|active| active.is_live())
    }

    /// Ensures the chat has a live agent process attached, then submits the prompt (or steers).
    #[allow(clippy::too_many_arguments)]
    pub fn submit_prompt(
        &self,
        chat_id: ChatId,
        workspace_id: WorkspaceId,
        provider: ProviderConfig,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        steer: bool,
        cx: &mut App,
        on_result: impl FnOnce(Result<(), PromptActionError>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.runtime();
        let db = Arc::clone(&self.inner.db);
        let pending_options_map = Arc::clone(&self.inner.pending_options);
        let template_cache = Arc::clone(&self.inner.provider_option_templates);
        let start_lock = self.chat_start_lock(&chat_id);

        let tokio_task = Tokio::spawn(cx, async move {
            let Some(runtime) = runtime else {
                return Err(PromptActionError::generic("Runtime is still starting"));
            };

            let active = {
                let _start_guard = start_lock.lock().await;
                let existing = runtime.get_active_chat(&chat_id);

                match existing {
                    Some(chat) if chat.is_live() && chat.phase() != ChatPhase::AuthRequired => {
                        if pending_options_map.lock().contains_key(&chat_id) {
                            let pre_start = PreStartChatOptions::default();

                            flush_pending_options_after_start(
                                &chat,
                                &chat_id,
                                &provider,
                                &pre_start,
                                false,
                                &pending_options_map,
                            )
                            .await?;
                        }

                        chat
                    }
                    maybe_chat => {
                        let force_reconnect = maybe_chat
                            .as_ref()
                            .is_some_and(|chat| chat.phase() == ChatPhase::AuthRequired);

                        start_or_reconnect_chat(
                            &runtime,
                            &db,
                            &pending_options_map,
                            &template_cache,
                            &chat_id,
                            &workspace_id,
                            &provider,
                            force_reconnect,
                        )
                        .await?
                    }
                }
            };

            let active_model = active
                .config_options()
                .into_iter()
                .find(|opt| {
                    opt.id.eq_ignore_ascii_case("model")
                        || opt
                            .category
                            .as_deref()
                            .is_some_and(|cat| cat.eq_ignore_ascii_case("model"))
                })
                .map(|opt| opt.current_value);

            debug!(
                chat_id = chat_id.as_str(),
                provider_id = provider.id.as_str(),
                provider_kind = provider.kind().as_str(),
                active_model = ?active_model,
                steer,
                "submitting prompt to active chat"
            );

            if steer
                && matches!(
                    active.phase(),
                    ChatPhase::Prompting | ChatPhase::AwaitingPermission
                )
            {
                return active
                    .steer_prompt(text, attachments, references)
                    .await
                    .map_err(PromptActionError::from_runtime);
            }

            active
                .submit_prompt(text, attachments, references)
                .map_err(PromptActionError::from_runtime)
        });

        cx.spawn(async move |cx| {
            let outcome = match tokio_task.await {
                Ok(result) => result,
                Err(err) => Err(PromptActionError::generic(format!(
                    "Prompt task failed: {err}"
                ))),
            };

            on_result(outcome, cx);
        })
        .detach();
    }

    /// Restarts the chat's agent process with fresh provider settings and optionally resumes a
    /// prompt queue paused by the prior authentication failure.
    pub fn reconnect_chat_after_auth(
        &self,
        chat_id: ChatId,
        workspace_id: WorkspaceId,
        provider: ProviderConfig,
        resume_paused_queue: bool,
        cx: &mut App,
        on_result: impl FnOnce(Result<(), PromptActionError>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.runtime();
        let db = Arc::clone(&self.inner.db);
        let pending_options_map = Arc::clone(&self.inner.pending_options);
        let template_cache = Arc::clone(&self.inner.provider_option_templates);
        let start_lock = self.chat_start_lock(&chat_id);

        let tokio_task = Tokio::spawn(cx, async move {
            let Some(runtime) = runtime else {
                return Err(PromptActionError::generic("Runtime is still starting"));
            };

            let _start_guard = start_lock.lock().await;

            let started = start_or_reconnect_chat(
                &runtime,
                &db,
                &pending_options_map,
                &template_cache,
                &chat_id,
                &workspace_id,
                &provider,
                true,
            )
            .await?;

            if resume_paused_queue && started.is_queue_paused_by_error() {
                let _ = started.resume_queue();
            }

            Ok(())
        });

        cx.spawn(async move |cx| {
            let outcome = match tokio_task.await {
                Ok(result) => result,
                Err(err) => Err(PromptActionError::generic(format!(
                    "Reconnect task failed: {err}"
                ))),
            };

            on_result(outcome, cx);
        })
        .detach();
    }

    pub fn cancel_turn(
        &self,
        chat_id: ChatId,
        cx: &mut App,
        on_result: impl FnOnce(Result<(), String>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.runtime();

        let tokio_task = gpui_tokio::Tokio::spawn(cx, async move {
            let Some(runtime) = runtime else {
                return Ok(());
            };

            runtime
                .cancel_turn(&chat_id)
                .await
                .map_err(|err| err.to_string())
        });

        cx.spawn(async move |cx| {
            let outcome = match tokio_task.await {
                Ok(result) => result,
                Err(err) => Err(format!("Cancel task failed: {err}")),
            };

            on_result(outcome, cx);
        })
        .detach();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn rewind_chat(
        &self,
        chat_id: ChatId,
        workspace_id: WorkspaceId,
        provider: ProviderConfig,
        target_turn: u32,
        scope: RewindScope,
        cx: &mut App,
        on_result: impl FnOnce(Result<RewindRuntimeOutcome, String>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.runtime();

        let tokio_task = gpui_tokio::Tokio::spawn(cx, async move {
            let Some(runtime) = runtime else {
                return Err("Runtime is still starting".to_string());
            };

            let mcp_servers = runtime
                .effective_mcp_servers(&workspace_id)
                .unwrap_or_default();

            runtime
                .rewind_chat(RewindRuntimeRequest {
                    chat_id,
                    provider,
                    target_turn,
                    scope,
                    mcp_servers,
                    allow_html_file_read: false,
                })
                .await
                .map_err(|err| err.to_string())
        });

        cx.spawn(async move |cx| {
            let outcome = match tokio_task.await {
                Ok(result) => result,
                Err(err) => Err(format!("Rewind task failed: {err}")),
            };

            on_result(outcome, cx);
        })
        .detach();
    }

    pub fn set_mode(
        &self,
        chat_id: ChatId,
        mode_id: String,
        cx: &mut App,
        on_result: impl FnOnce(Result<(), String>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.runtime();
        let start_lock = self.chat_start_lock(&chat_id);
        let pending_options_map = Arc::clone(&self.inner.pending_options);

        let tokio_task = gpui_tokio::Tokio::spawn(cx, async move {
            let Some(runtime) = runtime else {
                return Err("Runtime is still starting".to_string());
            };

            let _start_guard = start_lock.lock().await;

            if !runtime
                .get_active_chat(&chat_id)
                .is_some_and(|chat| chat.is_live())
            {
                pending_options_map
                    .lock()
                    .entry(chat_id)
                    .or_default()
                    .set_mode(mode_id);

                return Ok(());
            }

            runtime
                .set_mode(&chat_id, mode_id)
                .await
                .map_err(|err| err.to_string())
        });

        cx.spawn(async move |cx| {
            let outcome = match tokio_task.await {
                Ok(result) => result,
                Err(err) => Err(format!("Set mode task failed: {err}")),
            };

            on_result(outcome, cx);
        })
        .detach();
    }

    pub fn set_config_option(
        &self,
        chat_id: ChatId,
        config_id: String,
        value: String,
        cx: &mut App,
        on_result: impl FnOnce(Result<(), String>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.runtime();
        let start_lock = self.chat_start_lock(&chat_id);
        let pending_options_map = Arc::clone(&self.inner.pending_options);

        let tokio_task = gpui_tokio::Tokio::spawn(cx, async move {
            let Some(runtime) = runtime else {
                return Err("Runtime is still starting".to_string());
            };

            let _start_guard = start_lock.lock().await;

            if !runtime
                .get_active_chat(&chat_id)
                .is_some_and(|chat| chat.is_live())
            {
                debug!(
                    chat_id = chat_id.as_str(),
                    config_id = config_id.as_str(),
                    value = value.as_str(),
                    "set_config_option deferred to pending_options (chat not live)"
                );

                pending_options_map
                    .lock()
                    .entry(chat_id)
                    .or_default()
                    .set_config_option(config_id, value);

                return Ok(());
            }

            debug!(
                chat_id = chat_id.as_str(),
                config_id = config_id.as_str(),
                value = value.as_str(),
                "dispatching live set_config_option"
            );

            match runtime
                .set_config_option(&chat_id, config_id.clone(), value.clone())
                .await
            {
                Ok(()) => Ok(()),
                Err(err) => {
                    warn!(
                        chat_id = chat_id.as_str(),
                        config_id = config_id.as_str(),
                        value = value.as_str(),
                        error = %err,
                        "live set_config_option failed"
                    );

                    Err(err.to_string())
                }
            }
        });

        cx.spawn(async move |cx| {
            let outcome = match tokio_task.await {
                Ok(result) => result,
                Err(err) => Err(format!("Set config option task failed: {err}")),
            };

            on_result(outcome, cx);
        })
        .detach();
    }

    pub fn remove_queued_prompt(&self, chat_id: &ChatId, item_id: &str, cx: &App) -> bool {
        let Some(active) = self
            .runtime()
            .and_then(|runtime| runtime.get_active_chat(chat_id))
        else {
            return false;
        };

        let _guard = Tokio::handle(cx).enter();

        active.remove_queued_prompt(item_id)
    }

    pub fn pause_queue(&self, chat_id: &ChatId) {
        if let Some(active) = self
            .runtime()
            .and_then(|runtime| runtime.get_active_chat(chat_id))
        {
            active.pause_queue();
        }
    }

    pub fn clear_queue(&self, chat_id: &ChatId) {
        if let Some(active) = self
            .runtime()
            .and_then(|runtime| runtime.get_active_chat(chat_id))
        {
            active.clear_queue();
        }
    }

    pub fn set_queued_prompt_editing(
        &self,
        chat_id: &ChatId,
        item_id: &str,
        editing: bool,
        cx: &App,
    ) -> Result<bool> {
        let Some(active) = self
            .runtime()
            .and_then(|runtime| runtime.get_active_chat(chat_id))
        else {
            return Ok(false);
        };

        let _guard = Tokio::handle(cx).enter();

        Ok(active.set_queued_prompt_editing(item_id, editing)?)
    }

    pub fn update_queued_prompt(
        &self,
        chat_id: &ChatId,
        item_id: &str,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        cx: &App,
    ) -> Result<bool> {
        let Some(active) = self
            .runtime()
            .and_then(|runtime| runtime.get_active_chat(chat_id))
        else {
            return Ok(false);
        };

        let _guard = Tokio::handle(cx).enter();

        Ok(active.update_queued_prompt(item_id, text, attachments, references)?)
    }

    pub fn move_queued_prompt(&self, chat_id: &ChatId, item_id: &str, delta: isize) -> bool {
        self.runtime()
            .and_then(|runtime| runtime.get_active_chat(chat_id))
            .is_some_and(|active| active.move_queued_prompt(item_id, delta))
    }

    pub fn steer_queued_prompt(
        &self,
        chat_id: ChatId,
        item_id: String,
        cx: &mut App,
        on_result: impl FnOnce(Result<(), String>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.runtime();

        let tokio_task = Tokio::spawn(cx, async move {
            let Some(active) = runtime.and_then(|rt| rt.get_active_chat(&chat_id)) else {
                return Err("Chat is not running".to_string());
            };

            active
                .steer_queued_prompt(&item_id)
                .await
                .map_err(|err| err.to_string())
        });

        cx.spawn(async move |cx| {
            let outcome = match tokio_task.await {
                Ok(result) => result,
                Err(err) => Err(format!("Steer queued prompt task failed: {err}")),
            };

            on_result(outcome, cx);
        })
        .detach();
    }

    pub fn resume_queue(&self, chat_id: &ChatId, cx: &App) -> Result<()> {
        let Some(active) = self
            .runtime()
            .and_then(|runtime| runtime.get_active_chat(chat_id))
        else {
            return Ok(());
        };

        let _guard = Tokio::handle(cx).enter();

        active.resume_queue()?;

        Ok(())
    }

    pub fn set_artifact_status(
        &self,
        chat_id: &ChatId,
        artifact_id: &str,
        status: ArtifactStatus,
    ) -> bool {
        let Some(runtime) = self.runtime() else {
            return false;
        };

        runtime
            .set_artifact_status(chat_id, artifact_id, status)
            .unwrap_or(false)
    }

    pub fn respond_permission(
        &self,
        chat_id: &ChatId,
        permission_request_id: &str,
        decision: PermissionDecision,
    ) -> Result<()> {
        let runtime = self.runtime().context("runtime is not ready")?;

        runtime
            .respond_permission(chat_id, permission_request_id, decision)
            .map_err(|err| anyhow!("{err}"))
    }

    pub fn open_subagent(
        &self,
        chat_id: ChatId,
        subagent_id: SubagentId,
        page_size: Option<usize>,
        cx: &mut App,
        on_result: impl FnOnce(Option<OpenedSubagent>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.runtime();
        let db = Arc::clone(&self.inner.db);

        let tokio_task = Tokio::spawn(cx, async move {
            if let Some(runtime) = runtime {
                return runtime
                    .open_subagent(&chat_id, subagent_id, page_size)
                    .map(|(snapshot, handle)| OpenedSubagent { snapshot, handle });
            }

            let snapshot = load_dormant_subagent_snapshot(
                &chat_id,
                &subagent_id,
                page_size.unwrap_or(DEFAULT_PAGE_SIZE),
                &db.lock(),
            )?;

            Some(OpenedSubagent {
                snapshot,
                handle: SubagentStreamHandle::read_only(subagent_id),
            })
        });

        cx.spawn(async move |cx| {
            let outcome = tokio_task.await.ok().flatten();

            on_result(outcome, cx);
        })
        .detach();
    }

    pub fn load_subagent_page(
        &self,
        chat_id: ChatId,
        subagent_id: SubagentId,
        before_index: usize,
        page_size: usize,
        cx: &mut App,
        on_result: impl FnOnce(Option<ChatSnapshot>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.runtime();
        let db = Arc::clone(&self.inner.db);

        let tokio_task = Tokio::spawn(cx, async move {
            if let Some(runtime) = runtime {
                return runtime.load_subagent_page(&chat_id, &subagent_id, before_index, page_size);
            }

            let db_guard = db.lock();

            let summary = db_guard
                .list_chat_subagents(&chat_id)
                .ok()?
                .into_iter()
                .find(|rec| rec.summary.subagent_id == subagent_id)?
                .summary;

            load_dormant_subagent_page(
                &chat_id,
                &subagent_id,
                &summary,
                before_index,
                page_size,
                &db_guard,
            )
        });

        cx.spawn(async move |cx| {
            let outcome = tokio_task.await.ok().flatten();

            on_result(outcome, cx);
        })
        .detach();
    }

    pub fn stop_subagent(
        &self,
        chat_id: ChatId,
        subagent_id: SubagentId,
        cx: &mut App,
        on_result: impl FnOnce(Result<SubagentStopOutcome, String>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.runtime();

        let tokio_task = Tokio::spawn(cx, async move {
            let Some(runtime) = runtime else {
                return Ok(SubagentStopOutcome::NotRunning);
            };

            runtime
                .stop_subagent(&chat_id, subagent_id)
                .await
                .map_err(|err| err.to_string())
        });

        cx.spawn(async move |cx| {
            let outcome = match tokio_task.await {
                Ok(result) => result,
                Err(err) => Err(format!("Stop subagent task failed: {err}")),
            };

            on_result(outcome, cx);
        })
        .detach();
    }

    pub fn stop_background_task(
        &self,
        chat_id: ChatId,
        task_id: BackgroundTaskId,
        cx: &mut App,
        on_result: impl FnOnce(Result<SubagentStopOutcome, String>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.runtime();

        let tokio_task = Tokio::spawn(cx, async move {
            let Some(runtime) = runtime else {
                return Ok(SubagentStopOutcome::NotRunning);
            };

            runtime
                .stop_background_task(&chat_id, task_id)
                .await
                .map_err(|err| err.to_string())
        });

        cx.spawn(async move |cx| {
            let outcome = match tokio_task.await {
                Ok(result) => result,
                Err(err) => Err(format!("Stop background task failed: {err}")),
            };

            on_result(outcome, cx);
        })
        .detach();
    }

    /// Reads the tail of a background task's `output_file` (bounded to 256 KiB), resolving
    /// absolute paths, `file:///` URIs, cwd-relative paths, and Antigravity brain task logs, or
    /// falls back to `output_preview` / `summary` / `error` on a background executor.
    pub fn read_background_task_output(
        &self,
        chat_id: ChatId,
        task: BackgroundTask,
        cx: &mut App,
        on_loaded: impl FnOnce(BackgroundTaskOutputSnapshot, &mut AsyncApp) + 'static,
    ) {
        let bg = cx.background_executor().clone();
        let db = Arc::clone(&self.inner.db);

        cx.spawn(async move |cx| {
            let snapshot = bg
                .spawn(async move {
                    let external_chat_id = db
                        .lock()
                        .get_chat(&chat_id)
                        .ok()
                        .flatten()
                        .map(|chat| chat.external_chat_id.as_str().to_string());

                    load_background_task_output_blocking(chat_id, task, external_chat_id.as_deref())
                })
                .await;

            on_loaded(snapshot, cx);
        })
        .detach();
    }

    pub fn respond_question(
        &self,
        chat_id: &ChatId,
        question_request_id: &str,
        decision: QuestionDecision,
    ) -> Result<()> {
        let runtime = self.runtime().context("runtime is not ready")?;

        runtime
            .respond_question(chat_id, question_request_id, decision)
            .map_err(|err| anyhow!("{err}"))
    }

    pub fn respond_url(
        &self,
        chat_id: &ChatId,
        elicitation_request_id: &str,
        decision: UrlDecision,
    ) -> Result<()> {
        let runtime = self.runtime().context("runtime is not ready")?;

        runtime
            .respond_url(chat_id, elicitation_request_id, decision)
            .map_err(|err| anyhow!("{err}"))
    }

    /// Returns `true` when pre-trust scanning and native trust config writes apply to this launch.
    pub fn should_prepare_workspace_trust(
        &self,
        workspace: &WorkspaceConfig,
        provider: &ProviderConfig,
        global_auto_pre_trust: bool,
    ) -> bool {
        should_pre_trust_workspace(global_auto_pre_trust, workspace.trust_policy)
            && resolve_agent_trust_preset(provider.kind()).is_some()
    }

    pub fn prepare_workspace_trust(
        &self,
        workspace: &WorkspaceConfig,
        provider: &ProviderConfig,
        global_auto_pre_trust: bool,
    ) -> WorkspaceTrustPrepareResult {
        let stored_trust = self
            .inner
            .db
            .lock()
            .get_repo_script_trust(&workspace.id, WORKSPACE_PRETRUST_TARGET_KEY)
            .ok()
            .flatten();

        let env_opts = self.trust_env_options_for_provider(provider);

        prepare_workspace_pre_trust(
            workspace,
            provider.kind(),
            global_auto_pre_trust,
            stored_trust.as_ref(),
            &env_opts,
        )
    }

    pub fn approve_workspace_trust(
        &self,
        workspace: &WorkspaceConfig,
        provider: &ProviderConfig,
        global_auto_pre_trust: bool,
        bundle_hash: String,
        files: Vec<RepoScriptFileDigest>,
        mode: RepoScriptApprovalMode,
    ) -> WorkspaceTrustApproveResult {
        let existing = self
            .inner
            .db
            .lock()
            .get_repo_script_trust(&workspace.id, WORKSPACE_PRETRUST_TARGET_KEY)
            .ok()
            .flatten();

        let env_opts = self.trust_env_options_for_provider(provider);
        let db = Arc::clone(&self.inner.db);

        approve_workspace_scripts_and_pre_trust(
            workspace,
            Some(provider.kind()),
            global_auto_pre_trust,
            existing.as_ref(),
            bundle_hash,
            files,
            mode,
            now_ms(),
            |record| {
                let _ = db.lock().upsert_repo_script_trust(record);
            },
            &env_opts,
        )
    }

    fn trust_env_options_for_provider(
        &self,
        provider: &ProviderConfig,
    ) -> WorkspaceTrustEnvOptions {
        let (agent_home, mut env_map) = if let Some(agent_home) = &self.inner.trust_agent_home {
            let home_str = agent_home.to_string_lossy().to_string();

            let mut map = BTreeMap::new();

            map.insert("HOME".to_string(), home_str.clone());
            map.insert("USERPROFILE".to_string(), home_str);

            (Some(agent_home.clone()), map)
        } else {
            (None, env::vars().collect())
        };

        let effective = {
            let db = self.inner.db.lock();

            let provider_secrets = db.list_provider_secrets(&provider.id).unwrap_or_default();

            let global_env = db.get_global_env().unwrap_or_default();

            let global_secrets = db.list_global_secrets().unwrap_or_default();

            resolve_effective_provider_env(
                provider,
                &provider_secrets,
                &global_env,
                &global_secrets,
                &self.inner.cipher,
            )
        };

        apply_resolved_env(&mut env_map, &effective);

        apply_driver_dir_env(&mut env_map, &provider.options);

        WorkspaceTrustEnvOptions {
            agent_home,
            env: env_map,
        }
    }

    /// Overrides the local scan root directories for external session discovery (used in tests).
    pub fn set_external_scan_roots_override(&self, overrides: Option<ExternalScanRootsOverride>) {
        *self.inner.external_scan_roots_override.lock() = overrides;
    }

    /// Scans local Claude Code, Codex, and Antigravity session directories off the UI thread.
    pub fn scan_external_chats_disk(
        &self,
        workspace: WorkspaceConfig,
        providers: Vec<ProviderConfig>,
        cx: &mut App,
        on_result: impl FnOnce(Vec<ExternalChatCandidate>, &mut AsyncApp) + 'static,
    ) {
        let db = Arc::clone(&self.inner.db);
        let overrides = self.inner.external_scan_roots_override.lock().clone();
        let bridge = self.clone();

        let bg_task = cx.background_executor().spawn(async move {
            let scan_now = now_ms();

            let snapshot = {
                let guard = db.lock();

                load_external_scan_db_snapshot(&guard)
            };

            let (mut candidates, cache_updates) = run_parallel_external_disk_scan(
                &snapshot,
                &workspace,
                &providers,
                overrides.as_ref(),
                DEFAULT_MAX_FILES_PER_SOURCE,
            );

            for candidate in &mut candidates {
                if candidate.has_external_update == Some(true)
                    && let Some(existing_id) = candidate.existing_chat_id.as_ref()
                    && bridge.is_chat_starting_or_locally_active(existing_id, scan_now)
                {
                    candidate.has_external_update = None;
                }
            }

            {
                let guard = db.lock();

                commit_external_scan_cache_updates(&guard, &cache_updates);
            }

            candidates
        });

        cx.spawn(async move |cx| {
            let candidates = bg_task.await;

            on_result(candidates, cx);
        })
        .detach();
    }

    /// Queries enabled ACP and DSH providers via `list_chats` and merges results with disk candidates.
    pub fn sync_remote_external_chats(
        &self,
        workspace: WorkspaceConfig,
        providers: Vec<ProviderConfig>,
        current_candidates: Vec<ExternalChatCandidate>,
        cx: &mut App,
        on_result: impl FnOnce(Vec<ExternalChatCandidate>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.runtime();
        let db = Arc::clone(&self.inner.db);

        let tokio_task = Tokio::spawn(cx, async move {
            let Some(runtime) = runtime else {
                return current_candidates;
            };

            let remote = runtime
                .list_remote_external_chats(&providers, workspace.root_path.clone())
                .await;

            let guard = db.lock();

            merge_remote_external_chats(current_candidates, remote, &guard, &workspace)
        });

        cx.spawn(async move |cx| {
            if let Ok(merged) = tokio_task.await {
                on_result(merged, cx);
            }
        })
        .detach();
    }

    /// Reads bounded preview messages from an external session file off the UI thread.
    pub fn preview_external_chat(
        &self,
        source: ExternalChatSource,
        external_chat_id: ExternalChatId,
        file_path: String,
        max_messages: usize,
        cx: &mut App,
        on_result: impl FnOnce(Option<ExternalChatPreview>, &mut AsyncApp) + 'static,
    ) {
        let bg_task = cx.background_executor().spawn(async move {
            preview_external_chat_file(
                source,
                &external_chat_id,
                Path::new(&file_path),
                max_messages,
            )
        });

        cx.spawn(async move |cx| {
            let preview = bg_task.await;

            on_result(preview, cx);
        })
        .detach();
    }

    /// Lazily imports a single external session into SQLite without starting any harness subprocess.
    pub fn import_external_chat(
        &self,
        workspace: WorkspaceConfig,
        provider: ProviderConfig,
        candidate: ExternalChatCandidate,
        cx: &mut App,
        on_result: impl FnOnce(Result<(ChatRecord, ExternalChatImportOutcome), String>, &mut AsyncApp)
        + 'static,
    ) {
        let db = Arc::clone(&self.inner.db);
        let blobs = Arc::clone(&self.inner.blobs);

        let bg_task = cx.background_executor().spawn(async move {
            let guard = db.lock();

            import_external_chat_into_db(&guard, &blobs, &workspace, &provider, &candidate)
                .map_err(|err| err.to_string())
        });

        cx.spawn(async move |cx| {
            let outcome = bg_task.await;

            on_result(outcome, cx);
        })
        .detach();
    }

    /// Lazily imports a batch of external sessions into SQLite off the UI thread.
    pub fn import_external_chats_batch(
        &self,
        workspace: WorkspaceConfig,
        items: Vec<(ProviderConfig, ExternalChatCandidate)>,
        cx: &mut App,
        on_result: impl FnOnce(Vec<ChatRecord>, ExternalChatBatchImportOutcome, &mut AsyncApp) + 'static,
    ) {
        let db = Arc::clone(&self.inner.db);
        let blobs = Arc::clone(&self.inner.blobs);

        let bg_task = cx.background_executor().spawn(async move {
            let mut records = Vec::new();
            let mut batch = ExternalChatBatchImportOutcome::default();

            for (provider, candidate) in items {
                let result = {
                    let guard = db.lock();

                    import_external_chat_into_db(&guard, &blobs, &workspace, &provider, &candidate)
                };

                match result {
                    Ok((record, outcome)) => {
                        if outcome.already_existed {
                            if outcome.restored_from_lifecycle.is_some() {
                                batch.reopened_chat_ids.push(outcome.chat_id);
                            }
                        } else {
                            batch.imported_chat_ids.push(outcome.chat_id);
                        }

                        records.push(record);
                    }
                    Err(err) => {
                        batch.failed.push(ExternalChatBatchImportFailure {
                            external_chat_id: candidate.external_chat_id,
                            title: candidate.title,
                            error: err.to_string(),
                        });
                    }
                }
            }

            (records, batch)
        });

        cx.spawn(async move |cx| {
            let (records, batch) = bg_task.await;

            on_result(records, batch, cx);
        })
        .detach();
    }

    /// Returns the number of deleted external session tombstones recorded in SQLite.
    pub fn deleted_tombstone_count(&self) -> u64 {
        self.inner.db.lock().count_deleted_tombstones().unwrap_or(0)
    }

    fn is_chat_starting_or_locally_active(&self, chat_id: &ChatId, check_now: u64) -> bool {
        let starting = self
            .inner
            .chat_start_locks
            .lock()
            .get(chat_id)
            .is_some_and(|lock| lock.try_lock().is_err());

        if starting {
            return true;
        }

        self.runtime()
            .is_some_and(|rt| rt.is_chat_locally_active(chat_id, check_now))
    }

    /// Checks external disk change status for the given chat IDs off the UI thread.
    pub fn check_external_sync_for_chats(
        &self,
        chat_ids: Vec<ChatId>,
        cx: &mut App,
        on_result: impl FnOnce(Vec<ExternalChatSyncStatus>, &mut AsyncApp) + 'static,
    ) {
        let db = Arc::clone(&self.inner.db);
        let bridge = self.clone();

        let bg_task = cx.background_executor().spawn(async move {
            let check_now = now_ms();

            let mut records = Vec::new();

            {
                let guard = db.lock();

                for chat_id in chat_ids {
                    if let Ok(Some(record)) = guard.get_chat(&chat_id)
                        && record.backend_meta.external_import.is_some()
                    {
                        records.push(record);
                    }
                }
            }

            records
                .iter()
                .map(|record| {
                    if bridge.is_chat_starting_or_locally_active(&record.chat_id, check_now) {
                        build_local_activity_sync_status(record)
                    } else {
                        inspect_chat_external_sync(record, check_now)
                    }
                })
                .collect()
        });

        cx.spawn(async move |cx| {
            let statuses = bg_task.await;

            on_result(statuses, cx);
        })
        .detach();
    }

    /// Reloads an imported chat from its external JSONL file and updates its sync watermark.
    pub fn reload_external_chat(
        &self,
        chat_id: ChatId,
        provider: Option<ProviderConfig>,
        cx: &mut App,
        on_result: impl FnOnce(Result<(ChatRecord, ExternalChatSyncStatus), String>, &mut AsyncApp)
        + 'static,
    ) {
        let runtime = self.runtime();
        let db = Arc::clone(&self.inner.db);
        let blobs = Arc::clone(&self.inner.blobs);

        if let Some(runtime) = runtime {
            let mcp_servers = {
                let guard = db.lock();

                guard
                    .list_mcp_servers(&self.inner.cipher)
                    .unwrap_or_default()
            };

            let tokio_task = Tokio::spawn(cx, async move {
                runtime
                    .reload_external_chat(&chat_id, provider, mcp_servers)
                    .await
                    .map_err(|err| err.to_string())
            });

            cx.spawn(async move |cx| {
                let outcome = match tokio_task.await {
                    Ok(res) => res,
                    Err(err) => Err(format!("Reload task failed: {err}")),
                };

                on_result(outcome, cx);
            })
            .detach();

            return;
        }

        // Fallback when runtime is still initializing: hydrate directly into SQLite.
        let bg_task = cx.background_executor().spawn(async move {
            let guard = db.lock();

            let mut record = guard
                .get_chat(&chat_id)
                .map_err(|err| err.to_string())?
                .ok_or_else(|| "Conversation not found".to_string())?;

            let import_meta =
                record.backend_meta.external_import.clone().ok_or_else(|| {
                    "Conversation is not an imported external session".to_string()
                })?;

            let file_path = import_meta
                .file_path
                .clone()
                .ok_or_else(|| "External session has no local file".to_string())?;

            let items =
                hydrate_external_chat_file(import_meta.source, Path::new(&file_path), &blobs);

            if !items.is_empty() {
                guard
                    .replace_transcript(&chat_id, &items)
                    .map_err(|err| err.to_string())?;
            }

            if let Some(meta) = record.backend_meta.external_import.as_mut() {
                if let Some(disk) = read_file_watermark(Path::new(&file_path)) {
                    meta.synced_mtime_ms = Some(disk.mtime_ms);
                    meta.synced_size_bytes = Some(disk.size_bytes);
                }

                meta.dismissed_mtime_ms = None;
                meta.dismissed_size_bytes = None;
                meta.last_local_write_at_ms = None;
            }

            let reload_now = now_ms();

            record.updated_at_ms = record.updated_at_ms.max(reload_now);

            guard
                .update_chat(
                    &chat_id,
                    &ChatRecordPatch {
                        backend_meta: Some(record.backend_meta.clone()),
                        updated_at_ms: Some(record.updated_at_ms),
                        ..ChatRecordPatch::default()
                    },
                )
                .map_err(|err| err.to_string())?;

            let status = inspect_chat_external_sync(&record, now_ms());

            Ok((record, status))
        });

        cx.spawn(async move |cx| {
            let outcome = bg_task.await;

            on_result(outcome, cx);
        })
        .detach();
    }

    /// Persists the current disk watermark as dismissed for `chat_id`.
    pub fn dismiss_external_sync(
        &self,
        chat_id: ChatId,
        cx: &mut App,
        on_result: impl FnOnce(Result<Option<ExternalChatSyncStatus>, String>, &mut AsyncApp) + 'static,
    ) {
        let db = Arc::clone(&self.inner.db);

        let bg_task = cx.background_executor().spawn(async move {
            dismiss_chat_external_sync(&db.lock(), &chat_id).map_err(|err| err.to_string())
        });

        cx.spawn(async move |cx| {
            let outcome = bg_task.await;

            on_result(outcome, cx);
        })
        .detach();
    }

    /// Reads the Git branch for `cwd` once on GPUI's background executor without spawning a subprocess.
    pub fn read_git_branch(
        &self,
        cwd: PathBuf,
        cx: &mut App,
        on_result: impl FnOnce(WorkspaceGitBranch, &mut AsyncApp) + 'static,
    ) {
        let bg_task = cx
            .background_executor()
            .spawn(async move { read_git_branch_for_dir(&cwd) });

        cx.spawn(async move |cx| {
            let branch = bg_task.await;

            on_result(branch, cx);
        })
        .detach();
    }

    pub fn set_external_sync_monitoring_enabled(&self, enabled: bool) {
        if let Some(runtime) = self.runtime() {
            runtime.set_external_sync_monitoring_enabled(enabled);
        }
    }

    pub fn patch_app_state(
        &self,
        preferences_patch: Option<AppPreferencesPatch>,
        desktop_ui_patch: Option<DesktopUiStatePatch>,
    ) -> Result<PatchedAppState> {
        let monitor_toggle = preferences_patch
            .as_ref()
            .and_then(|patch| patch.monitor_external_session_changes);

        let patched = self.inner.db.lock().patch_persisted_app_state(
            preferences_patch,
            desktop_ui_patch,
            now_ms(),
        )?;

        if let Some(enabled) = monitor_toggle {
            self.set_external_sync_monitoring_enabled(enabled);
        }

        Ok(patched)
    }

    pub fn load_full_transcript(&self, chat_id: &ChatId) -> Result<Vec<TranscriptItem>> {
        if let Some(active) = self
            .runtime()
            .and_then(|runtime| runtime.get_active_chat(chat_id))
        {
            let (snapshot, _) = active.attach(None);

            return Ok(snapshot.items);
        }

        let slice = self
            .inner
            .db
            .lock()
            .get_transcript_slice(chat_id, &TranscriptSliceFilter::default())?;

        Ok(slice.items)
    }

    pub fn load_history_tail(&self, chat_id: &ChatId, page_size: usize) -> Result<TranscriptPage> {
        Ok(self
            .inner
            .db
            .lock()
            .get_transcript_tail(chat_id, page_size)?)
    }

    pub fn load_history_page(
        &self,
        chat_id: &ChatId,
        before_seq: usize,
        page_size: usize,
    ) -> Result<TranscriptPage> {
        Ok(self.inner.db.lock().get_transcript_page_before(
            chat_id,
            before_seq as i64,
            page_size,
        )?)
    }

    pub fn outline(&self, chat_id: &ChatId) -> Result<ConversationOutline> {
        if let Some(runtime) = self.runtime() {
            return Ok(runtime.outline(chat_id)?);
        }

        self.inner
            .db
            .lock()
            .get_conversation_outline(chat_id)?
            .context("conversation outline not found")
    }

    /// Loads all history pages from `before_seq` back through `target_seq` in one batched result.
    pub fn load_history_through_seq(
        &self,
        chat_id: &ChatId,
        before_seq: usize,
        target_seq: usize,
    ) -> Result<TranscriptPage> {
        let db = self.inner.db.lock();

        let mut pages: Vec<TranscriptPage> = Vec::new();
        let mut cursor = before_seq as i64;
        let mut total_items = before_seq;

        while cursor > target_seq as i64 {
            let page = db.get_transcript_page_before(chat_id, cursor, HISTORY_PAGE_SIZE)?;

            total_items = total_items.max(page.total_items);

            let Some(oldest_seq) = page.first_seq else {
                break;
            };

            if page.items.is_empty() || oldest_seq >= cursor {
                break;
            }

            cursor = oldest_seq;

            let reached_start = !page.has_more_before;

            pages.push(page);

            if reached_start {
                break;
            }
        }

        if pages.is_empty() {
            return Ok(TranscriptPage {
                first_seq: None,
                last_seq: None,
                has_more_before: false,
                total_items,
                items: Vec::new(),
            });
        }

        let total_len: usize = pages.iter().map(|page| page.items.len()).sum();
        let first_seq = pages.last().and_then(|oldest| oldest.first_seq);
        let last_seq = pages.first().and_then(|newest| newest.last_seq);
        let has_more_before = pages.last().is_some_and(|oldest| oldest.has_more_before);

        let mut combined = Vec::with_capacity(total_len);

        for mut page in pages.into_iter().rev() {
            combined.append(&mut page.items);
        }

        Ok(TranscriptPage {
            first_seq,
            last_seq,
            has_more_before,
            total_items,
            items: combined,
        })
    }
}

const MAX_BG_TASK_LOG_BYTES: usize = 256 * 1024;

fn normalize_local_log_path(raw: &str) -> String {
    normalize_local_path(raw)
}

fn resolve_background_task_log_path(
    task: &BackgroundTask,
    external_chat_id: Option<&str>,
) -> Option<PathBuf> {
    let mut conv_candidates: Vec<&str> = Vec::new();

    if let Some((prefix, _)) = task.task_id.as_str().split_once('/')
        && is_valid_antigravity_id(prefix)
    {
        conv_candidates.push(prefix);
    }

    if let Some(ext) = external_chat_id
        && is_valid_antigravity_id(ext)
        && !conv_candidates.contains(&ext)
    {
        conv_candidates.push(ext);
    }

    if let Some(raw_file) = task
        .output_file
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let normalized = normalize_local_log_path(raw_file);
        let direct = local_path_to_native_path_buf(&normalized);

        if direct.is_file() {
            return Some(direct);
        }

        if let Some(cwd) = task.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let joined = Path::new(cwd).join(&normalized);

            if joined.is_file() {
                return Some(joined);
            }
        }

        if !normalized.contains(['/', '\\']) && !conv_candidates.is_empty() {
            let roots = resolve_antigravity_roots(&BTreeMap::new());

            for root in &roots {
                for conv_id in &conv_candidates {
                    let candidate = root
                        .join("brain")
                        .join(conv_id)
                        .join(".system_generated")
                        .join("tasks")
                        .join(&normalized);

                    if candidate.is_file() {
                        return Some(candidate);
                    }
                }
            }
        }
    }

    // Fallback: Antigravity task IDs follow `<conv-id>/task-<N>` with logs at `tasks/task-<N>.log`.
    if let Some((_, suffix)) = task.task_id.as_str().split_once('/')
        && !suffix.is_empty()
        && !suffix.contains(['/', '\\'])
        && !conv_candidates.is_empty()
    {
        let file_name = if suffix.ends_with(".log") {
            suffix.to_string()
        } else {
            format!("{suffix}.log")
        };

        let roots = resolve_antigravity_roots(&BTreeMap::new());

        for root in &roots {
            for conv_id in &conv_candidates {
                let candidate = root
                    .join("brain")
                    .join(conv_id)
                    .join(".system_generated")
                    .join("tasks")
                    .join(&file_name);

                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    None
}

fn load_background_task_output_blocking(
    chat_id: ChatId,
    task: BackgroundTask,
    external_chat_id: Option<&str>,
) -> BackgroundTaskOutputSnapshot {
    let streaming = matches!(
        task.status,
        BackgroundTaskStatus::Pending
            | BackgroundTaskStatus::Running
            | BackgroundTaskStatus::Stopping
    );

    let mut truncated = false;
    let mut chunks = Vec::new();

    if let Some(path) = resolve_background_task_log_path(&task, external_chat_id)
        && let Ok(raw_bytes) = fs::read(&path)
    {
        let slice = if raw_bytes.len() > MAX_BG_TASK_LOG_BYTES {
            truncated = true;

            let start = raw_bytes.len() - MAX_BG_TASK_LOG_BYTES;

            let mut offset = start;

            while offset < raw_bytes.len() && raw_bytes[offset] != b'\n' {
                offset += 1;
            }

            if offset < raw_bytes.len() {
                &raw_bytes[offset + 1..]
            } else {
                &raw_bytes[start..]
            }
        } else {
            raw_bytes.as_slice()
        };

        let text = String::from_utf8_lossy(slice).into_owned();

        if !text.is_empty() {
            chunks.push(BackgroundTaskOutputChunk {
                text,
                channel: Some(BackgroundTaskOutputChannel::Stdout),
                at_ms: None,
                gap_before: truncated.then_some(true),
            });
        }
    }

    if chunks.is_empty()
        && let Some(preview) = task
            .output_preview
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        chunks.push(BackgroundTaskOutputChunk {
            text: preview.to_string(),
            channel: Some(BackgroundTaskOutputChannel::Log),
            at_ms: None,
            gap_before: None,
        });
    }

    if chunks.is_empty()
        && let Some(summary) = task
            .summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        chunks.push(BackgroundTaskOutputChunk {
            text: summary.to_string(),
            channel: Some(BackgroundTaskOutputChannel::Log),
            at_ms: None,
            gap_before: None,
        });
    }

    if chunks.is_empty()
        && let Some(err) = task
            .error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        chunks.push(BackgroundTaskOutputChunk {
            text: err.to_string(),
            channel: Some(BackgroundTaskOutputChannel::Stderr),
            at_ms: None,
            gap_before: None,
        });
    }

    BackgroundTaskOutputSnapshot {
        chat_id,
        task_id: task.task_id.clone(),
        summary: task,
        chunks,
        truncated,
        streaming,
        can_refresh: Some(streaming),
    }
}

/// Resolves the platform user-data directory, respecting `NMT_DATA_DIR` for isolated profiles.
pub fn resolve_data_dir() -> PathBuf {
    if let Some(override_dir) = env::var_os("NMT_DATA_DIR")
        && !override_dir.is_empty()
    {
        return PathBuf::from(override_dir);
    }

    #[cfg(target_os = "macos")]
    if let Some(home) = env::var_os("HOME") {
        return PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("NiuMaDev");
    }

    #[cfg(target_os = "windows")]
    if let Some(local_app_data) = env::var_os("LOCALAPPDATA")
        && !local_app_data.is_empty()
    {
        return PathBuf::from(local_app_data).join("NiuMaDev");
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = env::var_os("XDG_DATA_HOME")
            && !xdg.is_empty()
        {
            return PathBuf::from(xdg).join("NiuMaDev");
        }

        if let Some(home) = env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("NiuMaDev");
        }
    }

    env::temp_dir().join("NiuMaDev")
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

fn seed_default_providers_if_empty(db: &SqliteDatabase) -> Result<()> {
    if !db.list_providers()?.is_empty() {
        return Ok(());
    }

    let now = now_ms();

    for provider in default_builtin_providers() {
        db.upsert_provider(&provider, now)?;
    }

    Ok(())
}

#[derive(Clone, Debug, Default)]
struct PreStartChatOptions {
    saved_mode: Option<String>,
    saved_model: Option<String>,
    saved_thought_level: Option<String>,
}

fn load_prestart_chat_options(
    db: &Arc<Mutex<SqliteDatabase>>,
    chat_id: &ChatId,
) -> PreStartChatOptions {
    let Some(record) = db.lock().get_chat(chat_id).ok().flatten() else {
        return PreStartChatOptions::default();
    };

    let clean = |val: Option<String>| {
        val.and_then(|raw| {
            let trimmed = raw.trim();

            (!trimmed.is_empty()).then(|| trimmed.to_string())
        })
    };

    PreStartChatOptions {
        saved_mode: clean(record.last_mode_id),
        saved_model: clean(record.last_model_id),
        saved_thought_level: clean(record.last_thought_level),
    }
}

fn resolve_startup_mode_target(
    provider: &ProviderConfig,
    pre_start: &PreStartChatOptions,
    live_options: &[ChatConfigOption],
) -> Option<String> {
    let provider_kind = provider.kind();

    let desired = pre_start
        .saved_mode
        .as_deref()
        .and_then(|raw| normalize_provider_mode_id(provider_kind, raw))
        .or_else(|| resolve_provider_default_mode(provider))?;

    if desired == "full-access" {
        return Some(desired);
    }

    let live_mode_opt = live_options.iter().find(|opt| {
        opt.id.eq_ignore_ascii_case("mode")
            || opt
                .category
                .as_deref()
                .is_some_and(|cat| cat.eq_ignore_ascii_case("mode"))
    });

    if let Some(mode_opt) = live_mode_opt
        && !mode_opt.options.is_empty()
        && !mode_opt
            .options
            .iter()
            .any(|choice| choice.value == desired)
    {
        return None;
    }

    Some(desired)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartupModelSource {
    /// Historical `last_model_id` persisted on a resumed chat (best-effort; old models may be retired).
    SavedChat,
    /// Explicit `provider.models.default_model` configured in Provider Settings.
    ProviderDefault,
}

#[cfg(test)]
fn resolve_startup_model_target(
    provider: &ProviderConfig,
    pre_start: &PreStartChatOptions,
    live_options: &[ChatConfigOption],
) -> Option<String> {
    resolve_startup_model_target_with_source(provider, pre_start, live_options)
        .map(|(model, _)| model)
}

fn resolve_startup_model_target_with_source(
    provider: &ProviderConfig,
    pre_start: &PreStartChatOptions,
    live_options: &[ChatConfigOption],
) -> Option<(String, StartupModelSource)> {
    let live_model_opt = live_options.iter().find(|opt| {
        opt.id.eq_ignore_ascii_case("model")
            || opt
                .category
                .as_deref()
                .is_some_and(|cat| cat.eq_ignore_ascii_case("model"))
    });

    let custom_models = provider
        .models
        .as_ref()
        .map(|s| s.custom_models.as_slice())
        .unwrap_or(&[]);

    let is_allowed = |candidate: &str| -> bool {
        let Some(model_opt) = live_model_opt else {
            return true;
        };

        model_opt.options.is_empty()
            || model_opt
                .options
                .iter()
                .any(|choice| choice.value == candidate)
            || custom_models
                .iter()
                .any(|custom| custom.slug.trim() == candidate)
    };

    if let Some(saved) = pre_start.saved_model.as_deref() {
        if let Some(model_opt) = live_model_opt
            && !model_opt.options.is_empty()
            && let Some(matched) =
                resolve_saved_model_choice(provider.kind(), saved, &model_opt.options)
        {
            return Some((matched.to_string(), StartupModelSource::SavedChat));
        }

        if is_allowed(saved) {
            return Some((saved.to_string(), StartupModelSource::SavedChat));
        }
    }

    let configured_default = provider
        .models
        .as_ref()
        .and_then(|s| s.default_model.as_deref())
        .map(str::trim)
        .filter(|val| !val.is_empty())?;

    is_allowed(configured_default).then(|| {
        (
            configured_default.to_string(),
            StartupModelSource::ProviderDefault,
        )
    })
}

#[allow(clippy::too_many_arguments)]
async fn start_or_reconnect_chat(
    runtime: &Arc<AppRuntime>,
    db: &Arc<Mutex<SqliteDatabase>>,
    pending_options_map: &Arc<Mutex<HashMap<ChatId, PendingChatOptions>>>,
    template_cache: &Arc<Mutex<HashMap<ProviderId, Vec<ChatConfigOption>>>>,
    chat_id: &ChatId,
    workspace_id: &WorkspaceId,
    provider: &ProviderConfig,
    force_reconnect: bool,
) -> Result<Arc<ActiveChat>, PromptActionError> {
    let pre_start = load_prestart_chat_options(db, chat_id);

    let queued_snapshot: Vec<(String, String)> = pending_options_map
        .lock()
        .get(chat_id)
        .map(PendingChatOptions::ordered_config_options)
        .unwrap_or_default();

    let custom_models: Vec<&str> = provider
        .models
        .as_ref()
        .map(|m| m.custom_models.iter().map(|c| c.slug.as_str()).collect())
        .unwrap_or_default();

    debug!(
        chat_id = chat_id.as_str(),
        provider_id = provider.id.as_str(),
        provider_kind = provider.kind().as_str(),
        force_reconnect,
        custom_api_endpoint = %sanitize_endpoint_for_log(provider.options.custom_api_endpoint()),
        custom_api_key_redacted = provider
            .options
            .custom_api()
            .and_then(|api| api.api_key_redacted)
            .unwrap_or(false),
        default_model = ?provider.models.as_ref().and_then(|m| m.default_model.as_deref()),
        custom_models = ?custom_models,
        pre_start_saved_model = ?pre_start.saved_model,
        pre_start_saved_mode = ?pre_start.saved_mode,
        queued_config_options = ?queued_snapshot,
        "starting or reconnecting chat session"
    );

    let mcp_servers = runtime
        .effective_mcp_servers(workspace_id)
        .unwrap_or_default();

    let request = ResumeChatRequest {
        chat_id: chat_id.clone(),
        provider: provider.clone(),
        mcp_servers,
        allow_html_file_read: false,
    };

    let started = if force_reconnect {
        runtime
            .reconnect_chat(request)
            .await
            .map_err(PromptActionError::from_runtime)?
    } else {
        runtime
            .resume_chat(request)
            .await
            .map_err(PromptActionError::from_runtime)?
    };

    let initial_options = started.config_options();

    let initial_model_opt = initial_options.iter().find(|opt| {
        opt.id.eq_ignore_ascii_case("model")
            || opt
                .category
                .as_deref()
                .is_some_and(|cat| cat.eq_ignore_ascii_case("model"))
    });

    let initial_model_choices: Vec<&str> = initial_model_opt
        .map(|opt| opt.options.iter().map(|c| c.value.as_str()).collect())
        .unwrap_or_default();

    debug!(
        chat_id = chat_id.as_str(),
        provider_id = provider.id.as_str(),
        live_model_current = ?initial_model_opt.map(|opt| opt.current_value.as_str()),
        live_model_choices = ?initial_model_choices,
        "chat session live before pending option flush"
    );

    let flush_result = flush_pending_options_after_start(
        &started,
        chat_id,
        provider,
        &pre_start,
        true,
        pending_options_map,
    )
    .await;

    started.record_local_external_write_and_followup(false);

    let final_options = started.config_options();

    let final_model_current = final_options
        .iter()
        .find(|opt| {
            opt.id.eq_ignore_ascii_case("model")
                || opt
                    .category
                    .as_deref()
                    .is_some_and(|cat| cat.eq_ignore_ascii_case("model"))
        })
        .map(|opt| opt.current_value.as_str());

    debug!(
        chat_id = chat_id.as_str(),
        provider_id = provider.id.as_str(),
        final_model_current = ?final_model_current,
        "chat session ready after pending option flush"
    );

    if !final_options.is_empty() {
        template_cache
            .lock()
            .insert(provider.id.clone(), final_options);
    }

    flush_result?;

    Ok(started)
}

async fn flush_pending_options_after_start(
    active: &Arc<ActiveChat>,
    chat_id: &ChatId,
    provider: &ProviderConfig,
    pre_start: &PreStartChatOptions,
    reconcile_defaults: bool,
    pending_options_map: &Arc<Mutex<HashMap<ChatId, PendingChatOptions>>>,
) -> Result<(), PromptActionError> {
    let mut applied_defaults = !reconcile_defaults;
    let mut applied_default_thought = !reconcile_defaults;

    for _pass in 0..4 {
        let mut pending = pending_options_map
            .lock()
            .remove(chat_id)
            .unwrap_or_default();

        let mut auto_injected_model_source: Option<StartupModelSource> = None;

        if !applied_defaults {
            applied_defaults = true;

            let live_options = active.config_options();

            if pending.mode.is_none()
                && let Some(target_mode) =
                    resolve_startup_mode_target(provider, pre_start, &live_options)
            {
                pending.set_mode(target_mode);
            }

            let has_queued_model = pending
                .config_options
                .iter()
                .any(|(id, _)| id.eq_ignore_ascii_case("model"));

            if !has_queued_model {
                let resolved_target =
                    resolve_startup_model_target_with_source(provider, pre_start, &live_options);

                debug!(
                    chat_id = chat_id.as_str(),
                    provider_id = provider.id.as_str(),
                    saved_model = ?pre_start.saved_model,
                    configured_default_model = ?provider.models.as_ref().and_then(|m| m.default_model.as_deref()),
                    resolved_startup_model = ?resolved_target,
                    "resolved startup default model target"
                );

                if let Some((target_model, source)) = resolved_target {
                    pending.set_config_option("model".to_string(), target_model);

                    auto_injected_model_source = Some(source);
                }
            }
        }

        if pending.is_empty() && applied_defaults {
            if !applied_default_thought {
                apply_configured_default_thought_level(
                    active,
                    provider,
                    pre_start.saved_thought_level.as_deref(),
                )
                .await;
            }

            break;
        }

        if let Some(mode_id) = pending.mode.take() {
            let live_options = active.config_options();

            let already_matches = live_options.iter().any(|opt| {
                (opt.id.eq_ignore_ascii_case("mode")
                    || opt
                        .category
                        .as_deref()
                        .is_some_and(|cat| cat.eq_ignore_ascii_case("mode")))
                    && opt.current_value == mode_id
            });

            if !already_matches && let Err(err) = active.set_mode(mode_id.clone()).await {
                warn!(
                    chat_id = chat_id.as_str(),
                    mode_id = mode_id.as_str(),
                    error = %err,
                    "failed to apply queued pre-start mode"
                );
            }
        }

        let ordered_configs = pending.ordered_config_options();

        let had_explicit_thought = ordered_configs
            .iter()
            .any(|(id, _)| is_thought_level_option_id(id));

        let mut synced_thought_during_model_switch = false;

        for (config_id, value) in ordered_configs {
            let live_options = active.config_options();

            let matched = live_options.iter().find(|opt| {
                opt.id.eq_ignore_ascii_case(&config_id)
                    || opt
                        .category
                        .as_deref()
                        .is_some_and(|cat| cat.eq_ignore_ascii_case(&config_id))
            });

            let (target_id, already_matches) = match matched {
                Some(opt) => (opt.id.clone(), opt.current_value == value),
                None => (config_id.clone(), false),
            };

            let is_model_opt = config_id.eq_ignore_ascii_case("model");
            let is_auto_model = is_model_opt && auto_injected_model_source.is_some();

            let require_model_switch = is_model_opt
                && !matches!(
                    auto_injected_model_source,
                    Some(StartupModelSource::SavedChat)
                );

            let record_manual = !is_auto_model;
            let sync_thought = is_model_opt && !is_auto_model && !had_explicit_thought;

            let live_current = matched.map(|opt| opt.current_value.as_str());

            debug!(
                chat_id = chat_id.as_str(),
                config_id = config_id.as_str(),
                target_id = target_id.as_str(),
                value = value.as_str(),
                live_current = ?live_current,
                already_matches,
                is_auto_model,
                require_model_switch,
                "evaluating queued pre-start config option"
            );

            if !already_matches {
                match active
                    .set_config_option_with_options(
                        target_id.clone(),
                        value.clone(),
                        record_manual,
                        sync_thought,
                    )
                    .await
                {
                    Ok(()) => {
                        debug!(
                            chat_id = chat_id.as_str(),
                            config_id = target_id.as_str(),
                            value = value.as_str(),
                            is_auto_model,
                            "applied queued pre-start config option"
                        );

                        if sync_thought {
                            synced_thought_during_model_switch = true;
                        }
                    }
                    Err(err) => {
                        warn!(
                            chat_id = chat_id.as_str(),
                            config_id = target_id.as_str(),
                            value = value.as_str(),
                            live_current = ?live_current,
                            is_auto_model,
                            require_model_switch,
                            error = %err,
                            "failed to apply queued pre-start config option"
                        );

                        if require_model_switch {
                            return Err(PromptActionError::from_runtime(err));
                        }
                    }
                }
            }
        }

        if !applied_default_thought && !had_explicit_thought && !synced_thought_during_model_switch
        {
            applied_default_thought = true;

            apply_configured_default_thought_level(
                active,
                provider,
                pre_start.saved_thought_level.as_deref(),
            )
            .await;
        } else if had_explicit_thought || synced_thought_during_model_switch {
            applied_default_thought = true;
        }

        if !pending_options_map.lock().contains_key(chat_id) {
            break;
        }
    }

    Ok(())
}

async fn apply_configured_default_thought_level(
    active: &Arc<ActiveChat>,
    provider: &ProviderConfig,
    saved_thought_level: Option<&str>,
) {
    let settings = provider.models.as_ref();
    let live_options = active.config_options();

    let active_model = live_options
        .iter()
        .find(|opt| {
            opt.id.eq_ignore_ascii_case("model")
                || opt
                    .category
                    .as_deref()
                    .is_some_and(|cat| cat.eq_ignore_ascii_case("model"))
        })
        .map(|opt| opt.current_value.as_str());

    let spec = settings.and_then(|s| active_model.and_then(|slug| s.thought_level_spec(slug)));

    if spec.is_some_and(|s| s.supported == ModelThoughtLevelsPolicy::Disabled) {
        return;
    }

    let custom_allowed: Option<Vec<String>> = match spec.map(|s| &s.supported) {
        Some(ModelThoughtLevelsPolicy::Custom { levels }) => {
            let values: Vec<String> = levels
                .iter()
                .map(|entry| entry.value.trim().to_string())
                .filter(|val| !val.is_empty())
                .collect();

            (!values.is_empty()).then_some(values)
        }
        _ => None,
    };

    let thought_opt = live_options.iter().find(|opt| is_thought_level_option(opt));

    let (thought_id, current_value) = match thought_opt {
        Some(opt) => (opt.id.clone(), opt.current_value.as_str()),
        None if custom_allowed.is_some() => ("thought_level".to_string(), ""),
        None => return,
    };

    let is_choice_allowed = |candidate: &str| -> bool {
        if let Some(allowed) = &custom_allowed {
            allowed.iter().any(|choice| choice == candidate)
        } else if let Some(opt) = thought_opt
            && !opt.options.is_empty()
        {
            opt.options.iter().any(|choice| choice.value == candidate)
        } else {
            true
        }
    };

    let desired = [
        saved_thought_level,
        spec.and_then(|s| s.default_level.as_deref()),
        settings.and_then(|s| s.default_thought_level.as_deref()),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .filter(|val| !val.is_empty())
    .find(|candidate| is_choice_allowed(candidate));

    let Some(desired_effort) = desired else {
        return;
    };

    if current_value == desired_effort {
        return;
    }

    if let Err(err) = active
        .set_config_option_with_options(
            thought_id.clone(),
            desired_effort.to_string(),
            false,
            false,
        )
        .await
    {
        warn!(
            config_id = thought_id.as_str(),
            effort = desired_effort,
            error = %err,
            "failed to apply configured default thought level"
        );
    }
}

async fn probe_mcp_server(server: &McpServerConfig) -> McpVerifyOutcome {
    let started = Instant::now();

    match &server.transport {
        McpTransportConfig::Stdio { command, .. } => {
            let trimmed = command.trim();

            if trimmed.is_empty() {
                return McpVerifyOutcome {
                    ok: false,
                    detail: "Command is empty".to_string(),
                    latency_ms: started.elapsed().as_millis() as u64,
                };
            }

            let env_map = LoginShellEnv::resolve();

            if let Some(resolved) = LoginShellEnv::resolve_executable(trimmed, &env_map) {
                McpVerifyOutcome {
                    ok: true,
                    detail: resolved.display().to_string(),
                    latency_ms: started.elapsed().as_millis() as u64,
                }
            } else {
                McpVerifyOutcome {
                    ok: false,
                    detail: format!("Executable not found: {trimmed}"),
                    latency_ms: started.elapsed().as_millis() as u64,
                }
            }
        }
        McpTransportConfig::Http { url, .. } | McpTransportConfig::Sse { url, .. } => {
            let valid = match validate_mcp_http_url(url) {
                Ok(u) => u,
                Err(err) => {
                    return McpVerifyOutcome {
                        ok: false,
                        detail: err.user_message(),
                        latency_ms: started.elapsed().as_millis() as u64,
                    };
                }
            };

            let Some(addr) = extract_http_host_port(&valid) else {
                return McpVerifyOutcome {
                    ok: false,
                    detail: format!("Could not resolve host from URL: {valid}"),
                    latency_ms: started.elapsed().as_millis() as u64,
                };
            };

            match timeout(Duration::from_secs(4), TcpStream::connect(&addr)).await {
                Ok(Ok(_stream)) => McpVerifyOutcome {
                    ok: true,
                    detail: format!("Connected to {addr}"),
                    latency_ms: started.elapsed().as_millis() as u64,
                },
                Ok(Err(err)) => McpVerifyOutcome {
                    ok: false,
                    detail: format!("Connection failed ({addr}): {err}"),
                    latency_ms: started.elapsed().as_millis() as u64,
                },
                Err(_) => McpVerifyOutcome {
                    ok: false,
                    detail: format!("Connection timed out ({addr})"),
                    latency_ms: started.elapsed().as_millis() as u64,
                },
            }
        }
    }
}

fn extract_http_host_port(url: &str) -> Option<String> {
    let (default_port, rest) = if let Some(after) = url.strip_prefix("https://") {
        (443_u16, after)
    } else {
        let after = url.strip_prefix("http://")?;

        (80_u16, after)
    };

    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;

    if host_port.is_empty() {
        return None;
    }

    if host_port.starts_with('[') {
        if host_port.contains("]:") {
            Some(host_port.to_string())
        } else {
            Some(format!("{host_port}:{default_port}"))
        }
    } else if host_port.contains(':') {
        Some(host_port.to_string())
    } else {
        Some(format!("{host_port}:{default_port}"))
    }
}

fn find_config_option_value(options: &[ChatConfigOption], key: &str) -> Option<String> {
    options
        .iter()
        .find(|opt| {
            opt.id.eq_ignore_ascii_case(key)
                || opt
                    .category
                    .as_deref()
                    .is_some_and(|cat| cat.eq_ignore_ascii_case(key))
        })
        .map(|opt| opt.current_value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use nmd_protocol::chat::{ChatConfigOptionType, ConfigSelectOption};
    use nmd_protocol::provider::{
        AcpProviderOptions, AntigravityProviderOptions, ProviderModelSettings, ProviderOptions,
    };

    use super::*;

    fn sample_antigravity_live_options() -> Vec<ChatConfigOption> {
        vec![
            ChatConfigOption {
                id: "mode".to_string(),
                name: "Mode".to_string(),
                category: Some("mode".to_string()),
                description: None,
                option_type: ChatConfigOptionType::Select,
                current_value: "default".to_string(),
                options: vec![
                    ConfigSelectOption {
                        value: "default".to_string(),
                        name: "Default".to_string(),
                        description: None,
                        is_custom: None,
                        is_favorite: None,
                    },
                    ConfigSelectOption {
                        value: "accept-edits".to_string(),
                        name: "Accept edits".to_string(),
                        description: None,
                        is_custom: None,
                        is_favorite: None,
                    },
                    ConfigSelectOption {
                        value: "auto".to_string(),
                        name: "Auto".to_string(),
                        description: None,
                        is_custom: None,
                        is_favorite: None,
                    },
                    ConfigSelectOption {
                        value: "plan".to_string(),
                        name: "Plan".to_string(),
                        description: None,
                        is_custom: None,
                        is_favorite: None,
                    },
                ],
            },
            ChatConfigOption {
                id: "model".to_string(),
                name: "Model".to_string(),
                category: Some("model".to_string()),
                description: None,
                option_type: ChatConfigOptionType::Select,
                current_value: "gemini-4-neon".to_string(),
                options: vec![
                    ConfigSelectOption {
                        value: "gemini-4-neon".to_string(),
                        name: "Gemini 4 Neon".to_string(),
                        description: None,
                        is_custom: None,
                        is_favorite: None,
                    },
                    ConfigSelectOption {
                        value: "claude-opus-5-5".to_string(),
                        name: "Claude Opus 5.5".to_string(),
                        description: None,
                        is_custom: None,
                        is_favorite: None,
                    },
                ],
            },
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

        use nmd_protocol::chat::BackgroundTaskKind;

        let direct_task = BackgroundTask {
            task_id: BackgroundTaskId::from("conv-1/task-101"),
            group_id: "default".to_string(),
            turn: 1,
            task_kind: BackgroundTaskKind::Command,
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
        use nmd_protocol::mcp::McpServerConfig;
        use nmd_protocol::provider::{ClaudeProviderOptions, CustomModelEntry};
        use nmd_runtime::agent_client::{
            AgentClient, BoxFuture, ChatSessionStart, ClientCapabilities, ClientEvent,
            InitializeOutcome, ListedExternalChat, PromptOutcome, PromptSubmission,
            SharedAgentClient,
        };
        use nmd_runtime::app_runtime::{AgentClientFactory, ClientSpawnRequest};
        use nmd_runtime::error::RuntimeError;
        use tokio::sync::mpsc;

        struct RejectingModelClient {
            reject_error: Arc<Mutex<Option<(bool, String)>>>,
            model_calls: Arc<Mutex<Vec<String>>>,
        }

        impl AgentClient for RejectingModelClient {
            fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, RuntimeError>> {
                Box::pin(async {
                    Ok(InitializeOutcome {
                        agent_name: Some("Claude Code".to_string()),
                        agent_version: None,
                        capabilities: ClientCapabilities::default(),
                    })
                })
            }

            fn start_chat(
                &self,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async {
                    Ok(ChatSessionStart {
                        external_chat_id: ExternalChatId::from("ext-claude-1"),
                        config_options: vec![ChatConfigOption {
                            id: "model".to_string(),
                            name: "Model".to_string(),
                            category: Some("model".to_string()),
                            description: None,
                            option_type: ChatConfigOptionType::Select,
                            current_value: "default".to_string(),
                            options: vec![ConfigSelectOption {
                                value: "default".to_string(),
                                name: "Default (recommended)".to_string(),
                                description: None,
                                is_custom: None,
                                is_favorite: None,
                            }],
                        }],
                        commands: Vec::new(),
                    })
                })
            }

            fn load_chat(
                &self,
                external_chat_id: ExternalChatId,
                cwd: String,
                additional_dirs: Vec<String>,
                mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                let _ = external_chat_id;

                self.start_chat(cwd, additional_dirs, mcp_servers)
            }

            fn resume_chat(
                &self,
                external_chat_id: ExternalChatId,
                cwd: String,
                additional_dirs: Vec<String>,
                mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                self.load_chat(external_chat_id, cwd, additional_dirs, mcp_servers)
            }

            fn fork_chat(
                &self,
                source_external_chat_id: ExternalChatId,
                cwd: String,
                additional_dirs: Vec<String>,
                mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                let _ = source_external_chat_id;

                self.start_chat(cwd, additional_dirs, mcp_servers)
            }

            fn list_chats(
                &self,
                _cwd: Option<String>,
            ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, RuntimeError>> {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn send_prompt(
                &self,
                _external_chat_id: ExternalChatId,
                _submission: PromptSubmission,
            ) -> BoxFuture<'_, Result<PromptOutcome, RuntimeError>> {
                Box::pin(async {
                    Err(RuntimeError::internal(
                        "send_prompt must not be invoked when startup model switch fails",
                    ))
                })
            }

            fn cancel_turn(
                &self,
                _external_chat_id: ExternalChatId,
            ) -> BoxFuture<'_, Result<(), RuntimeError>> {
                Box::pin(async { Ok(()) })
            }

            fn set_mode(
                &self,
                _external_chat_id: ExternalChatId,
                _mode_id: String,
            ) -> BoxFuture<'_, Result<(), RuntimeError>> {
                Box::pin(async { Ok(()) })
            }

            fn set_config_option(
                &self,
                _external_chat_id: ExternalChatId,
                config_id: String,
                value: String,
            ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, RuntimeError>> {
                let reject_error = Arc::clone(&self.reject_error);
                let model_calls = Arc::clone(&self.model_calls);

                Box::pin(async move {
                    if config_id.eq_ignore_ascii_case("model") {
                        model_calls.lock().push(value.clone());

                        if let Some((is_auth, msg)) = reject_error.lock().clone() {
                            return Err(if is_auth {
                                RuntimeError::auth_required(msg)
                            } else {
                                RuntimeError::internal(msg)
                            });
                        }
                    }

                    Ok(Vec::new())
                })
            }

            fn close(&self) -> BoxFuture<'_, ()> {
                Box::pin(async {})
            }
        }

        struct RejectingFactory {
            reject_error: Arc<Mutex<Option<(bool, String)>>>,
            model_calls: Arc<Mutex<Vec<String>>>,
        }

        impl AgentClientFactory for RejectingFactory {
            fn spawn_client(
                &self,
                _request: ClientSpawnRequest,
            ) -> BoxFuture<
                '_,
                Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), RuntimeError>,
            > {
                let reject_error = Arc::clone(&self.reject_error);
                let model_calls = Arc::clone(&self.model_calls);

                Box::pin(async move {
                    let (_tx, rx) = mpsc::unbounded_channel();

                    let client: SharedAgentClient = Arc::new(RejectingModelClient {
                        reject_error,
                        model_calls,
                    });

                    Ok((client, rx))
                })
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let db = Arc::new(Mutex::new(SqliteDatabase::open_in_memory().expect("db")));
        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));

        let html_renders =
            Arc::new(HtmlRenderStore::open(dir.path().join("html")).expect("html renders"));

        let reject_error = Arc::new(Mutex::new(Some((
            false,
            "Model 'deepseek-flash' not found".to_string(),
        ))));

        let model_calls = Arc::new(Mutex::new(Vec::new()));

        let mut config = AppRuntimeConfig::new(Arc::clone(&db), blobs, html_renders);

        config.client_factory = Some(Arc::new(RejectingFactory {
            reject_error: Arc::clone(&reject_error),
            model_calls: Arc::clone(&model_calls),
        }));

        let runtime = AppRuntime::start(config).await.expect("start runtime");

        let ws_id = WorkspaceId::from("ws-claude-model-err");
        let ws_dir = dir.path().join("repo");

        fs::create_dir_all(&ws_dir).expect("create repo dir");

        db.lock()
            .upsert_workspace(
                &WorkspaceConfig {
                    id: ws_id.clone(),
                    name: "Repo".to_string(),
                    root_path: ws_dir.to_string_lossy().to_string(),
                    additional_dirs: Vec::new(),
                    trust_policy: None,
                    default_provider_id: None,
                    temporary: false,
                    created_at_ms: 1,
                    updated_at_ms: 1,
                },
                Some(0),
            )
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

        db.lock()
            .upsert_provider(&provider, 1)
            .expect("save provider");

        let pending_map: Arc<Mutex<HashMap<ChatId, PendingChatOptions>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let template_cache: Arc<Mutex<HashMap<ProviderId, Vec<ChatConfigOption>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        // 1. Queued custom model failure aborts startup instead of falling back to default.
        let chat_explicit = runtime
            .create_local_chat(
                &ws_id,
                &provider,
                ws_dir.to_string_lossy().to_string(),
                None,
            )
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

        provider.models.as_mut().expect("models").default_model =
            Some("deepseek-flash".to_string());

        db.lock()
            .upsert_provider(&provider, 2)
            .expect("update provider default_model");

        let chat_default = runtime
            .create_local_chat(
                &ws_id,
                &provider,
                ws_dir.to_string_lossy().to_string(),
                None,
            )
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
            .expect("create resumed chat");

        db.lock()
            .update_chat(
                &chat_resumed.chat_id,
                &ChatRecordPatch {
                    last_model_id: Some(Some("retired-model".to_string())),
                    ..ChatRecordPatch::default()
                },
            )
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
}
