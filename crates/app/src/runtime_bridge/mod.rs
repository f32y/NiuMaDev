//! Single-process bridge connecting the GPUI foreground thread to SQLite storage and
//! the Tokio-hosted `AppRuntime`.

mod chat_ops;
mod external_sessions;
mod providers_mcp;
mod session_startup;
mod workspace_trust;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, fs};

use anyhow::{Context as _, Result};
use gpui::{App, AsyncApp};
use gpui_tokio::Tokio;
use nmd_chat_ui::{ImageByteLoader, ImageSourceRef, LoadedImageBytes, read_local_image_file};
use nmd_protocol::chat::{
    BlobRef, ChatConfigOption, ChatPatch, ChatSnapshot, ConversationOutline, FileReference,
    SlashCommand, SubagentViewSnapshot, TranscriptItem,
};
use nmd_protocol::error::DomainErrorCode;
use nmd_protocol::id::{ChatId, DeviceId, ProviderId, TerminalId, ThemeId, WorkspaceId};
use nmd_protocol::mcp::McpServerConfig;
use nmd_protocol::provider::{DiscoveredProviderModel, ProviderConfig, ProviderEnvVar};
use nmd_protocol::remote::{RemoteActivePairing, RemoteHostConfigPatch, RemoteHostStatus};
use nmd_protocol::state::{
    AppPreferencesPatch, DesktopUiStatePatch, PatchedAppState, PersistedAppState,
    PersistedWindowBounds,
};
use nmd_protocol::terminal::TerminalRecord;
use nmd_protocol::theme::CustomThemeFile;
use nmd_protocol::workspace::{ChatKind, WorkspaceConfig, WorkspaceGitBranch};
use nmd_remote::RemoteHostService;
use nmd_runtime::app_runtime::{AgentClientFactory, AppRuntime, AppRuntimeConfig};
use nmd_runtime::builtin_mcp::discover_mcp_bridge_binary;
use nmd_runtime::error::RuntimeError;
use nmd_runtime::external_sessions::ExternalScanRootsOverride;
#[cfg(test)]
use nmd_runtime::provider_ops::OnboardingHarnessCandidate;
use nmd_runtime::provider_ops::PendingChatOptions;
use nmd_runtime::workspace::{
    WORKSPACE_PRETRUST_TARGET_KEY, WorkspaceFileSearchResult, read_git_branch_for_dir,
    sort_mcp_servers,
};
use nmd_runtime::{DEFAULT_COALESCE_MS, SubagentStreamHandle};
use nmd_storage::blob_store::{BlobPruneResult, BlobStore, BlobStoreStats};
use nmd_storage::database::SqliteDatabase;
use nmd_storage::database::search::SearchReader;
use nmd_storage::database::workspaces::TemporaryWorkspacePurge;
use nmd_storage::error::StorageError;
use nmd_storage::html_render_store::HtmlRenderStore;
use nmd_storage::records::{
    ChatListFilter, ChatRecord, EarlierChatFindSummary, GlobalSearchQuery, GlobalSearchResponse,
    RepoScriptTrustRecord, StorageStats, TranscriptPage, TranscriptSliceFilter,
};
use nmd_storage::secret_cipher::{
    SecretCipher, load_or_create_secret_key, redact_custom_api_for_client,
    redact_env_vars_for_client,
};
use nmd_storage::theme_store::{ThemeDeleteResult, ThemeImportResult, ThemeStore};
use nmd_terminal::TerminalRuntimeRegistry;
use parking_lot::Mutex;
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{Mutex as AsyncMutex, broadcast};
use tokio::task::spawn_blocking;
use tokio::time::sleep;
use tracing::warn;

pub const DEFAULT_HISTORY_TAIL_SIZE: usize = 100;
pub const HISTORY_PAGE_SIZE: usize = 200;
pub const DATABASE_FILE_NAME: &str = "nmd.sqlite";
pub const LEGACY_DATABASE_FILE_NAME: &str = "niumadev.sqlite";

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

/// Result of attaching a conversation view to the `AppRuntime` broadcast stream.
pub enum AttachedChat {
    Live {
        snapshot: ChatSnapshot,
        patches_rx: broadcast::Receiver<ChatPatch>,
    },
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
    search_reader: Option<Arc<SearchReader>>,
    search_backfill_started: AtomicBool,
    blobs: Arc<BlobStore>,
    themes: Arc<ThemeStore>,
    cipher: Arc<SecretCipher>,
    has_custom_client_factory: bool,
    runtime: Arc<AppRuntime>,
    runtime_services_ready: AtomicBool,
    runtime_error: Mutex<Option<String>>,
    terminal_registry: Mutex<Option<Arc<TerminalRuntimeRegistry>>>,
    remote_host: Mutex<Option<RemoteHostService>>,
    pending_options: Arc<Mutex<HashMap<ChatId, PendingChatOptions>>>,
    pending_warm_chats: Mutex<HashSet<ChatId>>,
    chat_start_locks: Arc<Mutex<HashMap<ChatId, Arc<AsyncMutex<()>>>>>,
    provider_option_templates: Arc<Mutex<HashMap<ProviderId, Vec<ChatConfigOption>>>>,
    workspace_commands_cache: Arc<Mutex<WorkspaceCommandsCache>>,
    external_scan_roots_override: Arc<Mutex<Option<ExternalScanRootsOverride>>>,
    #[cfg(test)]
    onboarding_candidates_override: Arc<Mutex<Option<Vec<OnboardingHarnessCandidate>>>>,
}

fn spawn_tokio_result<T: Send + 'static>(
    cx: &mut App,
    join_err_label: &'static str,
    fut: impl Future<Output = Result<T, String>> + Send + 'static,
    on_result: impl FnOnce(Result<T, String>, &mut AsyncApp) + 'static,
) {
    let task = Tokio::spawn(cx, fut);

    cx.spawn(async move |cx| {
        let outcome = match task.await {
            Ok(res) => res,
            Err(err) => Err(format!("{join_err_label}: {err}")),
        };

        on_result(outcome, cx);
    })
    .detach();
}

fn spawn_tokio_opt<T: Send + 'static>(
    cx: &mut App,
    fut: impl Future<Output = Option<T>> + Send + 'static,
    on_result: impl FnOnce(Option<T>, &mut AsyncApp) + 'static,
) {
    let task = Tokio::spawn(cx, fut);

    cx.spawn(async move |cx| {
        on_result(task.await.ok().flatten(), cx);
    })
    .detach();
}

fn spawn_tokio_or_else<T: Send + 'static>(
    cx: &mut App,
    fut: impl Future<Output = T> + Send + 'static,
    fallback: impl FnOnce() -> T + 'static,
    on_result: impl FnOnce(T, &mut AsyncApp) + 'static,
) {
    let task = Tokio::spawn(cx, fut);

    cx.spawn(async move |cx| {
        on_result(task.await.unwrap_or_else(|_| fallback()), cx);
    })
    .detach();
}

fn spawn_bg<T: Send + 'static>(
    cx: &mut App,
    work: impl FnOnce() -> T + Send + 'static,
    on_result: impl FnOnce(T, &mut AsyncApp) + 'static,
) {
    let task = cx.background_executor().spawn(async move { work() });

    cx.spawn(async move |cx| {
        on_result(task.await, cx);
    })
    .detach();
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

        let db_path = data_dir.join(DATABASE_FILE_NAME);
        let legacy_db_path = data_dir.join(LEGACY_DATABASE_FILE_NAME);

        SqliteDatabase::migrate_file_if_needed(&legacy_db_path, &db_path).with_context(|| {
            format!(
                "failed to migrate legacy SQLite database {} to {}",
                legacy_db_path.display(),
                db_path.display()
            )
        })?;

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
        let search_reader = db.db_path().and_then(|path| match SearchReader::open(path) {
            Ok(reader) => Some(Arc::new(reader)),
            Err(error) => {
                warn!(path = %path.display(), %error, "failed to open dedicated WAL search reader; falling back to shared DB");

                None
            }
        });

        let db = Arc::new(Mutex::new(db));
        let blobs = Arc::new(blobs);
        let html_renders = Arc::new(html_renders);
        let has_custom_client_factory = client_factory.is_some();

        let mut config = AppRuntimeConfig::new(
            Arc::clone(&db),
            Arc::clone(&blobs),
            Arc::clone(&html_renders),
        );

        config.cipher = Arc::clone(&cipher);
        config.client_factory = client_factory;
        config.coalesce_ms = DEFAULT_COALESCE_MS;
        config.mcp_bridge_binary = discover_mcp_bridge_binary();
        config.debug_log_dir = data_dir.as_ref().map(|dir| dir.join("logs"));

        let runtime = AppRuntime::new(config);

        runtime.ensure_default_providers()?;

        Ok(Self {
            inner: Arc::new(RuntimeBridgeInner {
                data_dir,
                trust_agent_home,
                db,
                search_reader,
                search_backfill_started: AtomicBool::new(false),
                blobs,
                themes: Arc::new(themes),
                cipher,
                has_custom_client_factory,
                runtime,
                runtime_services_ready: AtomicBool::new(false),
                runtime_error: Mutex::new(None),
                terminal_registry: Mutex::new(None),
                remote_host: Mutex::new(None),
                pending_options: Arc::new(Mutex::new(HashMap::new())),
                pending_warm_chats: Mutex::new(HashSet::new()),
                chat_start_locks: Arc::new(Mutex::new(HashMap::new())),
                provider_option_templates: Arc::new(Mutex::new(HashMap::new())),
                workspace_commands_cache: Arc::new(Mutex::new(HashMap::new())),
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
        self.inner
            .runtime_services_ready
            .load(Ordering::Acquire)
            .then(|| Arc::clone(&self.inner.runtime))
    }

    pub fn remote_host(&self) -> Option<RemoteHostService> {
        self.inner.remote_host.lock().clone()
    }

    pub fn remote_host_status(&self) -> Option<RemoteHostStatus> {
        self.remote_host().map(|host| host.status())
    }

    fn invalidate_provider_pools_async(&self, provider_id: Option<ProviderId>, cx: &App) {
        let runtime = Arc::clone(&self.inner.runtime);

        Tokio::spawn(cx, async move {
            runtime
                .invalidate_provider_pools(provider_id.as_ref())
                .await;
        })
        .detach();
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

        spawn_tokio_result(
            cx,
            "Tokio task error",
            async move {
                host.update_config(patch)
                    .await
                    .map_err(|err| err.to_string())
            },
            on_finished,
        );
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

    #[cfg(test)]
    pub fn desired_stream_coalesce_ms(&self) -> u64 {
        self.inner.runtime.stream_coalesce_ms()
    }

    /// Updates the backend streaming coalesce interval for active and newly attached chats.
    pub fn set_stream_coalesce_ms(&self, coalesce_ms: u64) {
        self.inner.runtime.set_stream_coalesce_ms(coalesce_ms);
    }

    pub fn runtime_error(&self) -> Option<String> {
        self.inner.runtime_error.lock().clone()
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
        let runtime = Arc::clone(&self.inner.runtime);

        spawn_tokio_or_else(
            cx,
            async move { runtime.file_index().search(&workspace, &query, limit).await },
            || WorkspaceFileSearchResult {
                files: Vec::new(),
                truncated: false,
            },
            on_result,
        );
    }

    /// Resolves a filesystem path into a workspace-relative `FileReference` off the UI thread.
    pub fn resolve_workspace_file_ref(
        &self,
        workspace: WorkspaceConfig,
        raw_path: String,
        cx: &mut App,
        on_result: impl FnOnce(Option<FileReference>, &mut AsyncApp) + 'static,
    ) {
        let runtime = Arc::clone(&self.inner.runtime);

        spawn_tokio_opt(
            cx,
            async move {
                runtime
                    .file_index()
                    .resolve_file_ref(&workspace, &raw_path)
                    .await
            },
            on_result,
        );
    }

    /// Runs a synchronous global search directly against SQLite (used by tests and fallback paths).
    pub fn global_search_sync(&self, query: &GlobalSearchQuery) -> Result<GlobalSearchResponse> {
        if let Some(reader) = &self.inner.search_reader {
            return Ok(reader.search(query)?);
        }

        Ok(self.inner.db.lock().global_search(query)?)
    }

    /// Executes a global conversation/workspace full-text search on a background thread using a
    /// dedicated WAL read-only connection when backed by a file database, cancelling any previous
    /// in-flight search query first.
    pub fn global_search(
        &self,
        query: GlobalSearchQuery,
        cx: &mut App,
        on_result: impl FnOnce(Result<GlobalSearchResponse, String>, &mut AsyncApp) + 'static,
    ) {
        let reader = self.inner.search_reader.clone();

        if let Some(r) = &reader {
            r.interrupt();
        }

        let db = Arc::clone(&self.inner.db);

        spawn_bg(
            cx,
            move || {
                let res = if let Some(reader) = reader {
                    reader.search(&query)
                } else {
                    db.lock().global_search(&query)
                };

                res.map_err(|err| err.to_string())
            },
            on_result,
        );
    }

    /// Counts matches in unloaded earlier transcript rows (`seq < before_seq`) for a single chat.
    pub fn find_earlier_chat_matches(
        &self,
        chat_id: &ChatId,
        before_seq: usize,
        query: &str,
        case_sensitive: bool,
    ) -> Result<EarlierChatFindSummary> {
        let before = i64::try_from(before_seq).unwrap_or(i64::MAX);

        if let Some(reader) = &self.inner.search_reader {
            return Ok(reader.find_earlier_in_chat(chat_id, before, query, case_sensitive)?);
        }

        Ok(self
            .inner
            .db
            .lock()
            .find_earlier_in_chat(chat_id, before, query, case_sensitive)?)
    }

    /// Starts the one-time background incremental search-index backfill for pre-v8 databases.
    pub fn start_search_index_backfill(&self, cx: &App) {
        if self
            .inner
            .search_backfill_started
            .swap(true, Ordering::AcqRel)
        {
            return;
        }

        let db = Arc::clone(&self.inner.db);

        Tokio::spawn(cx, async move {
            const BACKFILL_BATCH_SIZE: usize = 40;

            loop {
                let db_step = Arc::clone(&db);

                let step_result = spawn_blocking(move || {
                    let guard = db_step.lock();

                    if !guard.is_search_index_backfill_pending()? {
                        return Ok(true);
                    }

                    let progress = guard.backfill_search_index_batch(BACKFILL_BATCH_SIZE)?;

                    Ok::<bool, StorageError>(progress.done)
                })
                .await;

                match step_result {
                    Ok(Ok(true)) => break,
                    Ok(Ok(false)) => {
                        sleep(Duration::from_millis(35)).await;
                    }
                    Ok(Err(error)) => {
                        warn!(%error, "background search index backfill failed");

                        break;
                    }
                    Err(error) => {
                        warn!(%error, "background search index backfill task aborted");

                        break;
                    }
                }
            }
        })
        .detach();
    }

    /// Starts async background services (`BuiltinMcpServer`, `RemoteHostService`) on Tokio
    /// without blocking initial window paint.
    pub fn boot_async_runtime(
        &self,
        cx: &mut App,
        on_finished: impl FnOnce(Result<(), String>, &mut AsyncApp) + 'static,
    ) {
        self.start_search_index_backfill(cx);

        let bridge = self.clone();
        let runtime = Arc::clone(&self.inner.runtime);
        let in_memory_mode = self.inner.data_dir.is_none();

        let tokio_task = gpui_tokio::Tokio::spawn(cx, async move {
            runtime.start_services().await?;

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

            Ok::<_, RuntimeError>(remote_host)
        });

        cx.spawn(async move |cx| {
            let outcome = match tokio_task.await {
                Ok(Ok(remote_host)) => {
                    *bridge.inner.remote_host.lock() = remote_host;
                    *bridge.inner.runtime_error.lock() = None;

                    bridge
                        .inner
                        .runtime_services_ready
                        .store(true, Ordering::Release);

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

    pub fn upsert_workspace(&self, workspace: &WorkspaceConfig) -> Result<()> {
        self.inner.db.lock().upsert_workspace(workspace, None)?;

        self.inner
            .runtime
            .file_index()
            .invalidate(Some(&workspace.id));

        Ok(())
    }

    pub fn delete_workspace(&self, workspace_id: &WorkspaceId) -> Result<Vec<ChatId>> {
        self.inner
            .runtime
            .file_index()
            .invalidate(Some(workspace_id));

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
            self.inner
                .runtime
                .file_index()
                .invalidate(Some(workspace_id));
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

    pub fn read_git_branch(
        &self,
        cwd: PathBuf,
        cx: &mut App,
        on_result: impl FnOnce(WorkspaceGitBranch, &mut AsyncApp) + 'static,
    ) {
        spawn_bg(cx, move || read_git_branch_for_dir(&cwd), on_result);
    }

    pub fn patch_app_state(
        &self,
        preferences_patch: Option<AppPreferencesPatch>,
        desktop_ui_patch: Option<DesktopUiStatePatch>,
    ) -> Result<PatchedAppState> {
        Ok(self
            .inner
            .runtime
            .patch_app_state(preferences_patch, desktop_ui_patch)?)
    }

    pub fn load_full_transcript(&self, chat_id: &ChatId) -> Result<Vec<TranscriptItem>> {
        if let Some(snapshot) = self.inner.runtime.chat_snapshot(chat_id, None) {
            return Ok(snapshot.items);
        }

        let slice = self
            .inner
            .db
            .lock()
            .get_transcript_slice(chat_id, &TranscriptSliceFilter::default())?;

        Ok(slice.items)
    }

    pub fn load_history_page(
        &self,
        chat_id: &ChatId,
        before_seq: usize,
        page_size: usize,
    ) -> Result<TranscriptPage> {
        Ok(self
            .inner
            .runtime
            .load_history_page_before(chat_id, before_seq as i64, page_size)?)
    }

    pub fn outline(&self, chat_id: &ChatId) -> Result<ConversationOutline> {
        Ok(self.inner.runtime.outline(chat_id)?)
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
