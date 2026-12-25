//! Single-process bridge connecting the GPUI foreground thread to SQLite storage and
//! the Tokio-hosted `ChatRuntime`.

mod bots;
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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use std::{fs, result};

use anyhow::{Context as _, Result};
use gpui::{App, AppContext, AsyncApp, BackgroundExecutor, Global};
use gpui_tokio::{Tokio, run_blocking};
use nmd_base::FieldPatch;
use nmd_base::error::DomainErrorCode;
use nmd_base::id::{
    BlobId, ChatId, DeviceId, ProviderId, SubagentId, TerminalId, ThemeId, WorkspaceId,
};
use nmd_bot::{
    AutomationSchedulerConfig, AutomationSchedulerService, BotRuntimeService, BotServiceConfig,
};
use nmd_chat::error::ChatError;
#[cfg(test)]
use nmd_chat::external_sessions::ExternalScanRootsOverride;
use nmd_chat::host_events::HostEvent;
#[cfg(test)]
use nmd_chat::provider_ops::OnboardingHarnessCandidate;
use nmd_chat::provider_ops::PendingChatOptions;
use nmd_chat::runtime::{
    AgentClientFactory, ChatRuntime, ChatRuntimeConfig, ClientIdentity,
    ensure_default_providers_in_db,
};
use nmd_chat::workspace::{
    WORKSPACE_PRETRUST_TARGET_KEY, WorkspaceFileSearchResult, read_git_branch_for_dir,
    sort_mcp_servers,
};
use nmd_chat::{DEFAULT_COALESCE_MS, SubagentStreamHandle, ensure_items_diffs_precomputed};
use nmd_chat_ui::{
    HtmlDocumentLoader, ImageByteLoader, ImageSourceRef, LoadedImageBytes,
    MAX_LOCAL_IMAGE_FILE_BYTES, MAX_REMOTE_IMAGE_FILE_BYTES, PreparsedChatSnapshot,
    PreparsedHistoryItems, detect_media_type_from_bytes_and_path,
    is_blocked_network_or_device_path, local_file_stamp_from_metadata,
};
use nmd_platform::dirs;
use nmd_platform::memory::{MemorySnapshot, read_process_memory};
use nmd_platform::path::expand_leading_tilde;
use nmd_protocol::chat::{
    BlobRef, ChatConfigOption, ChatPatch, ConversationOutline, FileReference, StoredComposerDraft,
    SubagentSummary, TranscriptItem,
};
use nmd_protocol::chat_recap::{ChatRecapQuery, ChatRecapSnapshot};
use nmd_protocol::provider::DiscoveredProviderModel;
use nmd_protocol::workspace::{ChatType, WorkspaceGitBranch};
use nmd_remote::RemoteHostService;
use nmd_remote_core::protocol::{RemoteActivePairing, RemoteHostConfigPatch, RemoteHostStatus};
use nmd_storage::blob_store::{BlobPruneResult, BlobStore, BlobStoreStats};
use nmd_storage::error::StorageError;
use nmd_storage::html_render_store::HtmlRenderStore;
use nmd_storage::mcp::{McpServerConfig, PersistedMcpApprovals};
use nmd_storage::preferences::AppPreferencesPatch;
use nmd_storage::provider::{ProviderConfig, ProviderEnvVar};
use nmd_storage::records::{
    ChatListFilter, ChatRecord, EarlierChatFindSummary, GlobalSearchQuery, GlobalSearchResponse,
    RepoScriptTrustRecord, StorageStats, TerminalRecord, TranscriptPage, TranscriptSliceFilter,
    WorkspaceConfig,
};
use nmd_storage::secret_cipher::{SecretCipher, load_or_create_secret_key};
use nmd_storage::theme::CustomThemeFile;
use nmd_storage::theme_store::{ThemeDeleteResult, ThemeImportResult, ThemeStore};
use nmd_storage::{
    CoalesceKey, Database, DbRead, DbWrite, TemporaryWorkspacePurge, migrate_file_if_needed,
};
use nmd_terminal::TerminalRuntimeRegistry;
use parking_lot::Mutex;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use reqwest::redirect::Policy as RedirectPolicy;
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{Mutex as AsyncMutex, broadcast};
use tokio::task::block_in_place;
use tokio::time::timeout;
use tracing::warn;

use crate::app_identity::{APP_KEYRING_IDENTITY, APP_NAME, APP_VERSION};
use crate::app_state::{
    DESKTOP_UI_STATE_KEY, DesktopUiState, DesktopUiStatePatch, PersistedAppState,
};
use crate::memory_diagnostics::{
    MainThreadMemoryInput, TabMemorySnapshot, sample_tab_memory_blocking,
};
use crate::window::PersistedWindowBounds;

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
    pub fn from_chat_error(error: ChatError) -> Self {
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

/// Result of attaching a conversation view to the `ChatRuntime` broadcast stream.
pub enum AttachedChat {
    Live {
        prepared_snapshot: PreparsedChatSnapshot,
        patches_rx: broadcast::Receiver<ChatPatch>,
    },
}

/// Result of asynchronously recovering a lagged or gapped chat stream off the UI thread.
pub enum RecoveredChatStream {
    Patches(Vec<ChatPatch>),
    Snapshot(Box<AttachedChat>),
}

/// Paginated history batch with markdown blocks pre-parsed off the UI thread.
pub struct PreparedHistoryPage {
    pub start_index: usize,
    pub total_items: usize,
    pub prepared_items: PreparsedHistoryItems,
}

/// Attached live or dormant read-only subagent stream held by `SubagentSheet`.
pub struct OpenedSubagent {
    pub subagent_id: SubagentId,
    pub summary: SubagentSummary,
    pub prepared_view: PreparsedChatSnapshot,
    pub handle: SubagentStreamHandle,
}

/// Initial persisted desktop state hydrated synchronously on startup before the first frame.
#[derive(Clone, Debug)]
pub struct HydratedShellState {
    pub workspaces: Vec<WorkspaceConfig>,
    pub bot_home_workspaces: Vec<WorkspaceConfig>,
    pub removed_workspaces: Vec<WorkspaceConfig>,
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

/// Persisted child records re-hydrated when a previously soft-removed workspace is added again.
#[derive(Clone, Debug)]
pub struct RestoredWorkspaceData {
    pub workspace_id: WorkspaceId,
    pub chats: Vec<ChatRecord>,
    pub terminals: Vec<TerminalRecord>,
    pub drafts: BTreeMap<ChatId, StoredComposerDraft>,
    pub mcp_servers: Vec<McpServerConfig>,
    pub repo_script_trusts: Vec<RepoScriptTrustRecord>,
}

struct StartupDbHydration {
    state: HydratedShellState,
    persisted_mcp_approvals: PersistedMcpApprovals,
    purge: TemporaryWorkspacePurge,
}

/// Combined SQLite, blob store, terminal, and process memory diagnostics shown in
/// Settings -> Diagnostics.
#[derive(Clone, Debug)]
pub struct StorageDiagnosticsSnapshot {
    pub db: StorageStats,
    pub blobs: BlobStoreStats,
    pub active_terminal_ptys: usize,
    pub terminal_blocks_bytes: usize,
    pub memory: Option<MemorySnapshot>,
}

/// Result of probing an MCP server's executable path or HTTP/SSE endpoint reachability.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpVerifyOutcome {
    pub ok: bool,
    pub detail: String,
    pub latency_ms: u64,
}

pub(super) type ProviderOptionTemplateCache = Mutex<HashMap<ProviderId, Arc<[ChatConfigOption]>>>;

struct AppRuntimeInner {
    data_dir: Option<PathBuf>,
    bots_root: PathBuf,
    trust_agent_home: Option<PathBuf>,
    db: Database,
    search_backfill_started: AtomicBool,
    recap_backfill_started: AtomicBool,
    blobs: Arc<BlobStore>,
    themes: ThemeStore,
    cipher: Arc<SecretCipher>,
    has_custom_client_factory: bool,
    chat_runtime: Arc<ChatRuntime>,
    runtime_services_ready: AtomicBool,
    remote_image_client: OnceLock<reqwest::Client>,
    terminal_registry: OnceLock<Arc<TerminalRuntimeRegistry>>,
    bot_service: Mutex<Option<BotRuntimeService>>,
    automation_scheduler: Mutex<Option<AutomationSchedulerService>>,
    remote_host: Mutex<Option<RemoteHostService>>,
    initial_hydration: Mutex<Option<HydratedShellState>>,
    saved_window_bounds: Option<PersistedWindowBounds>,
    startup_purge_needs_blob_prune: AtomicBool,
    pending_options: Mutex<HashMap<ChatId, PendingChatOptions>>,
    chat_start_locks: Mutex<HashMap<ChatId, Arc<AsyncMutex<()>>>>,
    provider_option_templates: ProviderOptionTemplateCache,
    #[cfg(test)]
    external_scan_roots_override: Mutex<Option<ExternalScanRootsOverride>>,
    #[cfg(test)]
    onboarding_candidates_override: Mutex<Option<Vec<OnboardingHarnessCandidate>>>,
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
    let task = cx.background_spawn(async move { work() });
    cx.spawn(async move |cx| {
        on_result(task.await, cx);
    })
    .detach();
}

fn load_desktop_ui_state(db: &DbRead<'_>) -> Result<DesktopUiState, StorageError> {
    db.get_app_state_merged(DESKTOP_UI_STATE_KEY, DesktopUiState::default())
}

fn load_persisted_app_state(db: &DbRead<'_>) -> Result<PersistedAppState, StorageError> {
    Ok(PersistedAppState {
        preferences: db.get_preferences()?,
        desktop_ui: load_desktop_ui_state(db)?,
        drafts: db.list_drafts()?,
    })
}

fn patch_persisted_app_state(
    db: &mut DbWrite<'_>,
    preferences_patch: Option<AppPreferencesPatch>,
    desktop_ui_patch: Option<DesktopUiStatePatch>,
    updated_at_ms: u64,
) -> Result<(), StorageError> {
    db.transaction(|tx| {
        if let Some(patch) = preferences_patch {
            let _ = tx.patch_preferences(patch, updated_at_ms)?;
        }

        if let Some(patch) = desktop_ui_patch {
            let _ = tx.update_app_state_json(
                DESKTOP_UI_STATE_KEY,
                DesktopUiState::default(),
                updated_at_ms,
                |ui| ui.apply_patch(patch),
            )?;
        }

        Ok(())
    })
}

fn cleanup_temporary_workspaces_in_db(
    db: &mut DbWrite<'_>,
) -> Result<TemporaryWorkspacePurge, StorageError> {
    let purge = db.delete_temporary_workspaces()?;

    if !purge.workspace_ids.is_empty() {
        let removed_ws: HashSet<&WorkspaceId> = purge.workspace_ids.iter().collect();
        let removed_chats: HashSet<&ChatId> = purge.chat_ids.iter().collect();
        let removed_terms: HashSet<&TerminalId> = purge.terminal_ids.iter().collect();

        if let Ok(ui) = load_desktop_ui_state(&db.read()) {
            let mut patch = DesktopUiStatePatch::default();
            let mut changed = false;

            if ui
                .active_workspace_id
                .as_ref()
                .is_some_and(|id| removed_ws.contains(id))
            {
                patch.active_workspace_id = FieldPatch::Clear;
                changed = true;
            }

            if ui
                .active_chat_id
                .as_ref()
                .is_some_and(|id| removed_chats.contains(id))
            {
                patch.active_chat_id = FieldPatch::Clear;
                changed = true;
            }

            if ui
                .active_terminal_id
                .as_ref()
                .is_some_and(|id| removed_terms.contains(id))
            {
                patch.active_terminal_id = FieldPatch::Clear;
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
                let _ = patch_persisted_app_state(db, None, Some(patch), now_ms());
            }
        }
    }

    Ok(purge)
}

fn hydrate_shell_state_from_db(
    db: DbRead<'_>,
    cipher: &SecretCipher,
) -> Result<HydratedShellState, StorageError> {
    let workspaces = db.list_workspaces()?;
    let bot_home_workspaces = db.list_bot_home_workspaces()?;
    let removed_workspaces = db.list_removed_workspaces()?;
    let providers = db.list_providers_redacted()?;
    let global_env = db.get_global_env_redacted()?;
    let provider_model_caches = db.list_provider_model_caches()?;

    let chats = db.list_chats(&ChatListFilter {
        workspace_id: None,
        include_archived: false,
        include_bot_homes: true,
        chat_type: Some(ChatType::Main),
        parent_chat_id: None,
    })?;

    let terminals = db.list_terminals()?;
    let persisted_app_state = load_persisted_app_state(&db)?;
    let mcp_servers = sort_mcp_servers(&db.list_mcp_servers(cipher)?);
    let repo_script_trusts = db.list_repo_script_trusts(Some(WORKSPACE_PRETRUST_TARGET_KEY))?;

    Ok(HydratedShellState {
        workspaces,
        bot_home_workspaces,
        removed_workspaces,
        providers,
        global_env,
        provider_model_caches,
        chats,
        terminals,
        persisted_app_state,
        custom_themes: Vec::new(),
        mcp_servers,
        repo_script_trusts,
    })
}

fn run_startup_db_hydration(
    db: &mut DbWrite<'_>,
    cipher: &SecretCipher,
) -> Result<StartupDbHydration, StorageError> {
    ensure_default_providers_in_db(db)?;

    // Purge any temporary workspaces left behind by an earlier crash or forced exit before
    // hydrating the shell state so ephemeral directories never survive across restarts.
    let purge = cleanup_temporary_workspaces_in_db(db).unwrap_or_else(|err| {
        warn!(
            ?err,
            "failed to purge stale temporary workspaces on startup"
        );
        TemporaryWorkspacePurge::default()
    });

    let persisted_mcp_approvals = db.read().get_mcp_approvals()?;
    let state = hydrate_shell_state_from_db(db.read(), cipher)?;

    Ok(StartupDbHydration {
        state,
        persisted_mcp_approvals,
        purge,
    })
}

/// Shared handle to persisted storage and the lazily started async `ChatRuntime`.
/// Process-wide GPUI global holding the single long-lived `AppRuntime` instance so macOS
/// `on_reopen` reuses the open SQLite database and cipher key without re-running Keychain I/O.
#[derive(Default)]
pub struct GlobalAppRuntime {
    pub runtime: Option<AppRuntime>,
    pub opening: bool,
}

impl Global for GlobalAppRuntime {}

#[derive(Clone)]
pub struct AppRuntime {
    inner: Arc<AppRuntimeInner>,
}

impl AppRuntime {
    /// Opens persistent desktop storage at the default platform data directory (or `NMD_DATA_DIR`).
    pub fn open_default() -> Result<Self> {
        let data_dir = resolve_data_dir();
        Self::open_at(data_dir)
    }

    /// Opens persistent SQLite, blob, and HTML render storage inside `data_dir`.
    pub fn open_at(data_dir: PathBuf) -> Result<Self> {
        Self::open_at_with_factory(data_dir, None)
    }

    /// Opens persistent storage inside `data_dir` with an optional custom `AgentClientFactory`.
    pub fn open_at_with_factory(
        data_dir: PathBuf,
        client_factory: Option<Arc<dyn AgentClientFactory>>,
    ) -> Result<Self> {
        fs::create_dir_all(&data_dir)
            .with_context(|| format!("failed to create data directory {}", data_dir.display()))?;
        let db_path = data_dir.join(DATABASE_FILE_NAME);
        let legacy_db_path = data_dir.join(LEGACY_DATABASE_FILE_NAME);

        migrate_file_if_needed(&legacy_db_path, &db_path).with_context(|| {
            format!(
                "failed to migrate legacy SQLite database {} to {}",
                legacy_db_path.display(),
                db_path.display()
            )
        })?;

        let secret_key =
            load_or_create_secret_key(&data_dir.join("secret.key"), &APP_KEYRING_IDENTITY)
                .context("failed to load or create secret encryption key")?;
        let cipher = Arc::new(SecretCipher::new(&secret_key));
        let cipher_for_init = Arc::clone(&cipher);
        let (db, startup) = Database::open_and_hydrate(&db_path, move |db| {
            run_startup_db_hydration(db, &cipher_for_init)
        })
        .with_context(|| format!("failed to open SQLite database {}", db_path.display()))?;

        let blobs = BlobStore::open(data_dir.join("blobs"))
            .context("failed to open blob store directory")?;
        let html_renders = HtmlRenderStore::open(data_dir.join("html-renders"))
            .context("failed to open html render store directory")?;
        let themes = ThemeStore::open(data_dir.join("themes"));
        let bots_root = data_dir.join("bots");

        Self::from_parts(
            Some(data_dir),
            bots_root,
            None,
            db,
            startup,
            blobs,
            html_renders,
            themes,
            cipher,
            client_factory,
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
        let cipher = Arc::new(SecretCipher::ephemeral());
        let cipher_for_init = Arc::clone(&cipher);
        let (db, startup) = Database::open_in_memory_and_hydrate(move |db| {
            run_startup_db_hydration(db, &cipher_for_init)
        })
        .context("failed to open in-memory SQLite")?;
        let blobs = BlobStore::open(scratch_dir.join("blobs"))?;
        let html_renders = HtmlRenderStore::open(scratch_dir.join("html-renders"))?;
        let themes = ThemeStore::open(scratch_dir.join("themes"));
        let trust_agent_home = Some(scratch_dir.join("agent-home"));
        let bots_root = scratch_dir.join("bots");

        Self::from_parts(
            None,
            bots_root,
            trust_agent_home,
            db,
            startup,
            blobs,
            html_renders,
            themes,
            cipher,
            client_factory,
        )
    }

    #[cfg(test)]
    pub(crate) fn db_for_test(&self) -> Database {
        self.inner.db.clone()
    }

    /// Flushes all queued and coalesced writes on `nmd-db-writer`.
    pub async fn flush_db(&self) {
        let _ = self.inner.db.flush().await;
    }

    /// Performs ordered application shutdown: stops terminals and remote services, closes active
    /// agent sessions and child processes while SQLite is still open for final checkpoints, cleans
    /// temporary workspaces, and flushes/closes SQLite worker threads last.
    pub async fn shutdown(&self) {
        self.shutdown_all_terminals();
        let scheduler = self.inner.automation_scheduler.lock().take();

        if let Some(scheduler) = scheduler {
            if TokioHandle::try_current().is_ok() {
                let _ = timeout(Duration::from_secs(5), scheduler.shutdown()).await;
            } else {
                scheduler.shutdown().await;
            }
        }

        let bot_service = self.inner.bot_service.lock().take();

        if let Some(bot_service) = bot_service {
            if TokioHandle::try_current().is_ok() {
                let _ = timeout(Duration::from_secs(5), bot_service.shutdown()).await;
            } else {
                bot_service.shutdown().await;
            }
        }

        if let Some(host) = self.inner.remote_host.lock().take() {
            host.shutdown();
        }

        if TokioHandle::try_current().is_ok() {
            let _ = timeout(Duration::from_secs(5), self.inner.chat_runtime.shutdown()).await;
        } else {
            self.inner.chat_runtime.shutdown().await;
        }

        let _ = self.cleanup_temporary_workspaces().await;
        self.inner.db.shutdown().await;
    }

    async fn run_blocking_in_runtime<T: Send + 'static>(
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T> {
        #[cfg(test)]
        if TokioHandle::try_current().is_err() {
            return Ok(work());
        }

        run_blocking(work)
            .await
            .map_err(|err| anyhow::anyhow!("blocking task failed: {err}"))
    }

    #[allow(clippy::too_many_arguments)]
    fn from_parts(
        data_dir: Option<PathBuf>,
        bots_root: PathBuf,
        trust_agent_home: Option<PathBuf>,
        db: Database,
        mut startup: StartupDbHydration,
        blobs: BlobStore,
        html_renders: HtmlRenderStore,
        themes: ThemeStore,
        cipher: Arc<SecretCipher>,
        client_factory: Option<Arc<dyn AgentClientFactory>>,
    ) -> Result<Self> {
        let blobs = Arc::new(blobs);
        let html_renders = Arc::new(html_renders);
        let has_custom_client_factory = client_factory.is_some();
        startup.state.custom_themes = themes.list_custom_themes();
        let saved_window_bounds = startup.state.persisted_app_state.desktop_ui.window_bounds;

        let monitor_external_sync = startup
            .state
            .persisted_app_state
            .preferences
            .monitor_external_session_changes;

        let mcp_shared_idle_shutdown = startup
            .state
            .persisted_app_state
            .preferences
            .mcp_shared_idle_shutdown;

        let startup_purge_needs_blob_prune = !startup.purge.chat_ids.is_empty();
        let mut config =
            ChatRuntimeConfig::new(db.clone(), Arc::clone(&blobs), Arc::clone(&html_renders));
        config.cipher = Arc::clone(&cipher);
        config.client_identity = ClientIdentity::new(APP_NAME, APP_VERSION);
        config.client_factory = client_factory;
        config.coalesce_ms = DEFAULT_COALESCE_MS;
        config.discover_mcp_bridge_binary = true;
        config.debug_log_dir = data_dir.as_ref().map(|dir| dir.join("logs"));
        config.initial_mcp_approvals = Some(startup.persisted_mcp_approvals);
        config.initial_external_sync_monitoring_enabled = Some(monitor_external_sync);
        config.initial_mcp_shared_idle_shutdown = Some(mcp_shared_idle_shutdown);

        let chat_runtime = ChatRuntime::new(config);

        Ok(Self {
            inner: Arc::new(AppRuntimeInner {
                data_dir,
                bots_root,
                trust_agent_home,
                db,
                search_backfill_started: AtomicBool::new(false),
                recap_backfill_started: AtomicBool::new(false),
                blobs,
                themes,
                cipher,
                has_custom_client_factory,
                chat_runtime,
                runtime_services_ready: AtomicBool::new(false),
                remote_image_client: OnceLock::new(),
                terminal_registry: OnceLock::new(),
                bot_service: Mutex::new(None),
                automation_scheduler: Mutex::new(None),
                remote_host: Mutex::new(None),
                initial_hydration: Mutex::new(Some(startup.state)),
                saved_window_bounds,
                startup_purge_needs_blob_prune: AtomicBool::new(startup_purge_needs_blob_prune),
                pending_options: Mutex::new(HashMap::new()),
                chat_start_locks: Mutex::new(HashMap::new()),
                provider_option_templates: Mutex::new(HashMap::new()),
                #[cfg(test)]
                external_scan_roots_override: Mutex::new(None),
                #[cfg(test)]
                onboarding_candidates_override: Mutex::new(None),
            }),
        })
    }

    pub fn data_dir(&self) -> Option<&Path> {
        self.inner.data_dir.as_deref()
    }

    pub fn chat_runtime(&self) -> Option<Arc<ChatRuntime>> {
        self.inner
            .runtime_services_ready
            .load(Ordering::Acquire)
            .then(|| Arc::clone(&self.inner.chat_runtime))
    }

    pub fn remote_host(&self) -> Option<RemoteHostService> {
        self.inner.remote_host.lock().clone()
    }

    pub fn remote_host_status(
        &self,
        cx: &App,
    ) -> impl Future<Output = Option<RemoteHostStatus>> + 'static {
        let host = self.remote_host();
        let task = Tokio::spawn(cx, async move { Some(host?.status().await) });
        async move { task.await.ok().flatten() }
    }

    fn invalidate_provider_pools_async(&self, provider_id: Option<ProviderId>, cx: &App) {
        let runtime = Arc::clone(&self.inner.chat_runtime);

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

    pub fn start_remote_pairing(
        &self,
        cx: &App,
    ) -> impl Future<Output = Result<RemoteActivePairing, String>> + 'static {
        let host = self.remote_host();
        let task = Tokio::spawn(cx, async move {
            let host = host.ok_or_else(|| "Remote host is still starting".to_string())?;
            host.start_pairing().await.map_err(|err| err.to_string())
        });
        async move { task.await.map_err(|err| err.to_string())? }
    }

    pub fn cancel_remote_pairing(&self, cx: &App) -> impl Future<Output = ()> + 'static + use<> {
        let host = self.remote_host();

        let task = Tokio::spawn(cx, async move {
            if let Some(host) = host {
                host.cancel_pairing();
            }
        });

        async move {
            let _ = task.await;
        }
    }

    pub fn revoke_remote_device(
        &self,
        device_id: &DeviceId,
        cx: &App,
    ) -> impl Future<Output = Result<bool, String>> + 'static + use<> {
        let host = self.remote_host();
        let device_id = device_id.clone();

        let task = Tokio::spawn(cx, async move {
            let host = host.ok_or_else(|| "Remote host is still starting".to_string())?;
            host.revoke_device(&device_id)
                .await
                .map_err(|err| err.to_string())
        });

        async move { task.await.map_err(|err| err.to_string())? }
    }

    #[cfg(test)]
    pub fn desired_stream_coalesce_ms(&self) -> u64 {
        self.inner.chat_runtime.stream_coalesce_ms()
    }

    /// Updates the backend streaming coalesce interval for active and newly attached chats.
    pub fn set_stream_coalesce_ms(&self, coalesce_ms: u64) {
        self.inner.chat_runtime.set_stream_coalesce_ms(coalesce_ms);
    }

    pub fn blob_store(&self) -> &Arc<BlobStore> {
        &self.inner.blobs
    }

    pub fn image_byte_loader(&self, cx: &App) -> ImageByteLoader {
        let inner = Arc::clone(&self.inner);
        let handle = Tokio::handle(cx);

        Arc::new(move |source| match source {
            ImageSourceRef::Blob { blob_id, .. } => {
                let stored = inner
                    .blobs
                    .get(blob_id)
                    .ok_or_else(|| format!("Image blob {} not found", blob_id.as_str()))?;

                Ok(LoadedImageBytes {
                    bytes: stored.bytes,
                    media_type: Some(stored.reference.media_type),
                    reveal_path: inner.blobs.blob_path(blob_id),
                    file_stamp: None,
                })
            }
            ImageSourceRef::LocalFile { path } => {
                if is_blocked_network_or_device_path(path.as_ref()) {
                    return Err("Network or device image paths are not allowed".to_string());
                }
                let expanded = expand_leading_tilde(path.as_ref());
                read_local_image_file(&expanded)
            }
            ImageSourceRef::RemoteUrl { url } => {
                let client = inner
                    .remote_image_client
                    .get_or_init(build_remote_image_http_client);
                fetch_remote_image_bytes(url.as_ref(), client, &handle)
            }
            ImageSourceRef::DataUri { .. } => {
                Err("Data URIs are decoded directly by the image cache".to_string())
            }
        })
    }

    pub fn html_document_loader(&self) -> HtmlDocumentLoader {
        let html_renders = Arc::clone(self.inner.chat_runtime.html_renders());

        Arc::new(move |render_id| {
            html_renders
                .get(render_id)
                .map(|stored| stored.html)
                .ok_or_else(|| format!("HTML render {} not found", render_id.as_str()))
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
        let runtime = Arc::clone(&self.inner.chat_runtime);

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
        let runtime = Arc::clone(&self.inner.chat_runtime);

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

    /// Runs an async global search directly against the `Database` search worker (used by tests).
    #[cfg(test)]
    pub async fn global_search_for_test(
        &self,
        query: GlobalSearchQuery,
    ) -> Result<GlobalSearchResponse> {
        let _ = self.inner.db.flush().await;
        Ok(self.inner.db.search_global(query).await?)
    }

    /// Executes a global conversation/workspace full-text search on the dedicated interruptible
    /// WAL search worker, cancelling any previous in-flight search query automatically.
    pub fn global_search(
        &self,
        query: GlobalSearchQuery,
        cx: &mut App,
        on_result: impl FnOnce(Result<GlobalSearchResponse, String>, &mut AsyncApp) + 'static,
    ) {
        let db = self.inner.db.clone();
        cx.spawn(async move |cx| {
            let outcome = db.search_global(query).await.map_err(|err| err.to_string());
            on_result(outcome, cx);
        })
        .detach();
    }

    /// Counts matches in unloaded earlier transcript rows (`seq < before_seq`) for a single chat.
    pub async fn find_earlier_chat_matches(
        &self,
        chat_id: &ChatId,
        before_seq: usize,
        query: &str,
        case_sensitive: bool,
    ) -> Result<EarlierChatFindSummary> {
        let before = i64::try_from(before_seq).unwrap_or(i64::MAX);
        Ok(self
            .inner
            .db
            .find_earlier_in_chat(chat_id.clone(), before, query.to_string(), case_sensitive)
            .await?)
    }

    /// Queries local Chat Recap statistics off-thread, releasing the WAL reader pool before
    /// aggregating rows in memory.
    pub async fn query_chat_recap(&self, query: ChatRecapQuery) -> Result<ChatRecapSnapshot> {
        Ok(self.inner.db.query_chat_recap(query).await?)
    }

    /// Starts the one-time background incremental Chat Recap stats backfill for pre-v14 databases.
    pub fn start_recap_stats_backfill(&self, cx: &App) {
        if self
            .inner
            .recap_backfill_started
            .swap(true, Ordering::AcqRel)
        {
            return;
        }

        let db = self.inner.db.clone();
        let bg = cx.background_executor().clone();
        let timer_bg = bg.clone();

        bg.spawn(async move {
            const BACKFILL_BATCH_SIZE: usize = 120;

            loop {
                let pending = match db.read(|db| db.is_recap_stats_backfill_pending()).await {
                    Ok(pending) => pending,
                    Err(error) => {
                        warn!(%error, "background chat recap backfill check failed");
                        break;
                    }
                };

                if !pending {
                    break;
                }

                match db
                    .write(|db| db.backfill_recap_stats_batch(BACKFILL_BATCH_SIZE))
                    .await
                {
                    Ok(progress) if progress.done => break,
                    Ok(_) => {
                        timer_bg.timer(Duration::from_millis(25)).await;
                    }
                    Err(error) => {
                        warn!(%error, "background chat recap backfill failed");
                        break;
                    }
                }
            }
        })
        .detach();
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

        let db = self.inner.db.clone();
        let bg = cx.background_executor().clone();
        let timer_bg = bg.clone();

        bg.spawn(async move {
            const BACKFILL_BATCH_SIZE: usize = 40;

            loop {
                let pending = match db.read(|db| db.is_search_index_backfill_pending()).await {
                    Ok(pending) => pending,
                    Err(error) => {
                        warn!(%error, "background search index backfill check failed");
                        break;
                    }
                };

                if !pending {
                    break;
                }

                match db
                    .write(|db| db.backfill_search_index_batch(BACKFILL_BATCH_SIZE))
                    .await
                {
                    Ok(progress) if progress.done => break,
                    Ok(_) => {
                        timer_bg.timer(Duration::from_millis(35)).await;
                    }
                    Err(error) => {
                        warn!(%error, "background search index backfill failed");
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
        if self.inner.runtime_services_ready.load(Ordering::Acquire) {
            cx.spawn(async move |cx| {
                on_finished(Ok(()), cx);
            })
            .detach();
            return;
        }

        self.start_search_index_backfill(cx);
        self.start_recap_stats_backfill(cx);
        let bridge = self.clone();
        let runtime = Arc::clone(&self.inner.chat_runtime);
        let in_memory_mode = self.inner.data_dir.is_none();
        let needs_blob_prune = self
            .inner
            .startup_purge_needs_blob_prune
            .swap(false, Ordering::AcqRel);
        let bridge_for_prune = self.clone();
        let db_for_bots = self.inner.db.clone();
        let bots_root = self.inner.bots_root.clone();

        let tokio_task = gpui_tokio::Tokio::spawn(cx, async move {
            if needs_blob_prune {
                let _ = bridge_for_prune.prune_orphan_blobs().await;
            }

            runtime.start_services().await?;

            let bot_service = match BotRuntimeService::start(BotServiceConfig {
                db: db_for_bots.clone(),
                chat_runtime: Arc::clone(&runtime),
                bots_root,
            })
            .await
            {
                Ok(service) => Some(service),
                Err(error) => {
                    warn!(%error, "failed to start BotRuntimeService");
                    None
                }
            };

            let automation_scheduler = if let Some(service) = bot_service.clone() {
                match AutomationSchedulerService::start(AutomationSchedulerConfig::new(
                    db_for_bots,
                    Arc::clone(&runtime),
                    service,
                ))
                .await
                {
                    Ok(scheduler) => Some(scheduler),
                    Err(error) => {
                        warn!(%error, "failed to start AutomationSchedulerService");
                        None
                    }
                }
            } else {
                None
            };

            let remote_host = if in_memory_mode {
                RemoteHostService::start_with_options(
                    Arc::clone(&runtime),
                    APP_VERSION.to_string(),
                    Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                    false,
                )
                .await
                .ok()
            } else {
                RemoteHostService::start(Arc::clone(&runtime), APP_VERSION.to_string())
                    .await
                    .ok()
            };

            Ok::<_, ChatError>((bot_service, automation_scheduler, remote_host))
        });

        cx.spawn(async move |cx| {
            let outcome = match tokio_task.await {
                Ok(Ok((bot_service, automation_scheduler, remote_host))) => {
                    *bridge.inner.bot_service.lock() = bot_service;
                    *bridge.inner.automation_scheduler.lock() = automation_scheduler;
                    *bridge.inner.remote_host.lock() = remote_host;
                    bridge
                        .inner
                        .runtime_services_ready
                        .store(true, Ordering::Release);

                    Ok(())
                }
                Ok(Err(err)) => Err(err.to_string()),
                Err(err) => Err(format!("Tokio runtime join error: {err}")),
            };

            on_finished(outcome, cx);
        })
        .detach();
    }

    /// Consumes the one-shot startup hydration snapshot captured when the database was opened.
    pub fn hydrate_initial_state(&self) -> Result<HydratedShellState> {
        self.inner
            .initial_hydration
            .lock()
            .take()
            .context("startup hydration state was already consumed")
    }

    async fn rehydrate_shell_state_db(&self) -> Result<HydratedShellState> {
        let _ = self.inner.db.flush().await;

        let cipher = Arc::clone(&self.inner.cipher);

        Ok(self
            .inner
            .db
            .read(move |db| hydrate_shell_state_from_db(db, &cipher))
            .await?)
    }

    /// Asynchronously re-hydrates persisted shell state after flushing pending writes without
    /// re-opening SQLite or re-reading OS keyring secrets (used by macOS `on_reopen`).
    pub async fn rehydrate_shell_state(
        &self,
        bg: &BackgroundExecutor,
    ) -> Result<HydratedShellState> {
        let mut state = self.rehydrate_shell_state_db().await?;
        let inner = Arc::clone(&self.inner);
        state.custom_themes = bg
            .spawn(async move { inner.themes.list_custom_themes() })
            .await;
        Ok(state)
    }

    /// Asynchronously re-hydrates persisted state after flushing pending writes (used by tests).
    #[cfg(test)]
    pub async fn rehydrate_state_for_test(&self) -> Result<HydratedShellState> {
        let mut state = self.rehydrate_shell_state_db().await?;
        state.custom_themes = self.inner.themes.list_custom_themes();
        Ok(state)
    }

    /// Re-populates the cached startup hydration snapshot after tests seed SQLite directly before
    /// mounting `MainView`.
    #[cfg(test)]
    pub async fn refresh_initial_hydration_for_test(&self) -> Result<()> {
        let state = self.rehydrate_state_for_test().await?;
        *self.inner.initial_hydration.lock() = Some(state);
        Ok(())
    }

    pub fn load_saved_window_bounds(&self) -> Option<PersistedWindowBounds> {
        self.inner.saved_window_bounds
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

    pub async fn list_repo_script_trusts(&self) -> Result<Vec<RepoScriptTrustRecord>> {
        let _ = self.inner.db.flush().await;
        Ok(self
            .inner
            .db
            .read(|db| db.list_repo_script_trusts(Some(WORKSPACE_PRETRUST_TARGET_KEY)))
            .await?)
    }

    pub fn delete_repo_script_trust(&self, workspace_id: &WorkspaceId) {
        let workspace_id = workspace_id.clone();
        self.inner.db.write_detached(move |db| {
            let _ =
                db.delete_repo_script_trust(&workspace_id, Some(WORKSPACE_PRETRUST_TARGET_KEY))?;
            Ok(())
        });
    }

    pub async fn storage_diagnostics_snapshot(
        &self,
        bg: &BackgroundExecutor,
    ) -> Result<StorageDiagnosticsSnapshot> {
        let _ = self.inner.db.flush().await;

        let db = self.inner.db.read(|db| db.get_storage_stats()).await?;
        let blobs_store = Arc::clone(&self.inner.blobs);
        let runtime = self.clone();

        let (blobs, active_terminal_ptys, terminal_blocks_bytes, memory) = bg
            .spawn(async move {
                let blobs = blobs_store.get_stats();
                let (active_terminal_ptys, terminal_blocks_bytes) = runtime.terminal_diagnostics();
                let memory = read_process_memory();
                (blobs, active_terminal_ptys, terminal_blocks_bytes, memory)
            })
            .await;

        Ok(StorageDiagnosticsSnapshot {
            db,
            blobs,
            active_terminal_ptys,
            terminal_blocks_bytes,
            memory,
        })
    }

    /// Samples per-tab backend memory, native terminal buffers, and external OS process trees on a
    /// background blocking thread without stalling GPUI frames.
    pub(crate) async fn sample_tab_memory(
        &self,
        input: MainThreadMemoryInput,
        bg: &BackgroundExecutor,
    ) -> TabMemorySnapshot {
        let runtime = self.clone();
        bg.spawn(async move { sample_tab_memory_blocking(&runtime, input) })
            .await
    }

    pub fn terminal_registry(&self) -> Option<Arc<TerminalRuntimeRegistry>> {
        self.inner.terminal_registry.get().cloned()
    }

    /// Lazily creates the process-wide `TerminalRuntimeRegistry` bound to GPUI's Tokio runtime.
    pub fn ensure_terminal_registry(&self, cx: &App) -> Arc<TerminalRuntimeRegistry> {
        self.ensure_terminal_registry_with_handle(Tokio::handle(cx))
    }

    pub fn ensure_terminal_registry_with_handle(
        &self,
        handle: TokioHandle,
    ) -> Arc<TerminalRuntimeRegistry> {
        Arc::clone(
            self.inner
                .terminal_registry
                .get_or_init(|| Arc::new(TerminalRuntimeRegistry::new(handle))),
        )
    }

    pub fn terminal_diagnostics(&self) -> (usize, usize) {
        self.inner
            .terminal_registry
            .get()
            .map_or((0, 0), |reg| (reg.active_count(), reg.total_blocks_bytes()))
    }

    pub fn shutdown_all_terminals(&self) {
        if let Some(registry) = self.inner.terminal_registry.get() {
            registry.shutdown_all();
        }
    }

    pub fn upsert_terminal(&self, record: &TerminalRecord) {
        let record = record.clone();
        self.inner
            .db
            .write_detached(move |db| db.upsert_terminal(&record));
    }

    pub fn update_terminal_meta(&self, id: &TerminalId, title: &str, cwd: &str, shell: &str) {
        let id_key = id.clone();
        let id_write = id.clone();
        let title = title.to_string();
        let cwd = cwd.to_string();
        let shell = shell.to_string();
        let now = now_ms();

        self.inner
            .db
            .write_coalesced(CoalesceKey::TerminalMeta(id_key), move |db| {
                let _ = db.update_terminal_meta(&id_write, &title, &cwd, &shell, now)?;
                Ok(())
            });
    }

    pub fn rename_terminal(&self, id: &TerminalId, custom_title: Option<&str>) {
        let id = id.clone();
        let custom_title = custom_title.map(str::to_string);
        let now = now_ms();
        self.inner.db.write_detached(move |db| {
            let _ = db.rename_terminal(&id, custom_title.as_deref(), now)?;
            Ok(())
        });
    }

    pub fn set_terminal_hibernated(&self, id: &TerminalId, hibernated: bool) {
        let id_key = id.clone();
        let id_write = id.clone();
        let now = now_ms();

        self.inner
            .db
            .write_coalesced(CoalesceKey::TerminalHibernated(id_key), move |db| {
                let _ = db.set_terminal_hibernated(&id_write, hibernated, now)?;
                Ok(())
            });
    }

    pub fn set_terminal_drawer_open(&self, id: &TerminalId, open: bool) {
        let id_key = id.clone();
        let id_write = id.clone();
        let now = now_ms();

        self.inner.db.write_coalesced(
            CoalesceKey::ScopedState("terminal_drawer_open", id_key.as_str().to_string()),
            move |db| {
                let _ = db.set_terminal_drawer_open(&id_write, open, now)?;
                Ok(())
            },
        );
    }

    pub fn promote_drawer_to_tab(&self, id: &TerminalId, promoted_at_ms: u64) {
        let id = id.clone();
        self.inner.db.write_detached(move |db| {
            let _ = db.promote_drawer_to_tab(&id, promoted_at_ms)?;
            Ok(())
        });
    }

    pub fn rebind_chat_drawer(&self, from_chat_id: &ChatId, to_chat_id: &ChatId) {
        let from_chat_id = from_chat_id.clone();
        let to_chat_id = to_chat_id.clone();
        let now = now_ms();
        self.inner.db.write_detached(move |db| {
            let _ = db.rebind_chat_drawer(&from_chat_id, &to_chat_id, now)?;
            Ok(())
        });
    }

    pub fn delete_terminal(&self, id: &TerminalId) {
        let id = id.clone();
        self.inner.db.write_detached(move |db| {
            let _ = db.delete_terminal(&id)?;
            Ok(())
        });
    }

    pub async fn clear_transcript_cache(&self) -> Result<usize> {
        Ok(self
            .inner
            .db
            .write(|db| db.clear_transcript_cache())
            .await?)
    }

    pub async fn clear_deleted_tombstones(&self) -> Result<usize> {
        Ok(self
            .inner
            .db
            .write(|db| db.clear_deleted_tombstones())
            .await?)
    }

    async fn load_referenced_blob_ids(&self) -> Result<HashSet<BlobId>> {
        let _ = self.inner.db.flush().await;
        Ok(self
            .inner
            .db
            .read(|db| db.list_referenced_blob_ids())
            .await?)
    }

    pub async fn prune_orphan_blobs(&self) -> Result<BlobPruneResult> {
        let referenced = self.load_referenced_blob_ids().await?;
        let blobs_store = Arc::clone(&self.inner.blobs);
        Self::run_blocking_in_runtime(move || blobs_store.prune_unreferenced(&referenced, 0)).await
    }

    pub async fn prune_orphan_blobs_on(&self, bg: &BackgroundExecutor) -> Result<BlobPruneResult> {
        let referenced = self.load_referenced_blob_ids().await?;
        let blobs_store = Arc::clone(&self.inner.blobs);
        let result = bg
            .spawn(async move { blobs_store.prune_unreferenced(&referenced, 0) })
            .await;
        Ok(result)
    }

    pub fn upsert_workspace(&self, workspace: &WorkspaceConfig) {
        let workspace_write = workspace.clone();
        let host_events = self.inner.chat_runtime.host_events().clone();

        self.inner.db.write_detached(move |db| {
            db.upsert_workspace(&workspace_write, None)?;
            host_events.emit(HostEvent::WorkspacesChanged);
            Ok(())
        });

        self.inner
            .chat_runtime
            .file_index()
            .invalidate(Some(&workspace.id));
    }

    fn teardown_workspace_runtime(
        &self,
        workspace_id: &WorkspaceId,
        chats: Vec<(ChatId, bool)>,
        cx: &App,
    ) {
        self.inner
            .chat_runtime
            .file_index()
            .invalidate(Some(workspace_id));

        if chats.is_empty() {
            return;
        }

        {
            let mut pending = self.inner.pending_options.lock();
            for (chat_id, _) in &chats {
                pending.remove(chat_id);
            }
        }

        {
            let mut start_locks = self.inner.chat_start_locks.lock();
            for (chat_id, _) in &chats {
                start_locks.remove(chat_id);
            }
        }

        if let Some(runtime) = self.chat_runtime() {
            Tokio::handle(cx).spawn(async move {
                for (target, persist_checkpoint) in chats {
                    runtime
                        .close_chat_without_db(&target, persist_checkpoint)
                        .await;
                }
            });
        }
    }

    pub fn delete_workspace(&self, workspace_id: &WorkspaceId, chat_ids: Vec<ChatId>, cx: &App) {
        let teardown_targets: Vec<(ChatId, bool)> = chat_ids
            .iter()
            .map(|chat_id| (chat_id.clone(), false))
            .collect();
        self.teardown_workspace_runtime(workspace_id, teardown_targets, cx);
        let workspace_id = workspace_id.clone();
        let host_events = self.inner.chat_runtime.host_events().clone();

        self.inner.db.write_detached(move |db| {
            let _ = db.delete_workspace(&workspace_id)?;
            host_events.emit(HostEvent::WorkspacesChanged);

            for chat_id in chat_ids {
                host_events.emit(HostEvent::ChatDeleted { chat_id });
            }
            Ok(())
        });
    }

    pub fn remove_workspace_keep_data(
        &self,
        workspace_id: &WorkspaceId,
        chats: Vec<(ChatId, bool)>,
        removed_at_ms: u64,
        cx: &App,
    ) {
        // Checkpoint persisted live chats to SQLite before tearing down processes.
        self.teardown_workspace_runtime(workspace_id, chats, cx);
        let workspace_id = workspace_id.clone();
        let host_events = self.inner.chat_runtime.host_events().clone();

        self.inner.db.write_detached(move |db| {
            let _ = db.remove_workspace_keep_data(&workspace_id, removed_at_ms)?;
            host_events.emit(HostEvent::WorkspacesChanged);
            Ok(())
        });
    }

    pub async fn restore_workspace_and_hydrate(
        &self,
        workspace: WorkspaceConfig,
    ) -> Result<RestoredWorkspaceData> {
        let cipher = Arc::clone(&self.inner.cipher);
        let ws_write = workspace.clone();

        let restored = self
            .inner
            .db
            .write(move |db| {
                let _ = db.restore_workspace(&ws_write)?;

                let rx = db.read();

                let chats = rx.list_chats(&ChatListFilter {
                    workspace_id: Some(ws_write.id.clone()),
                    include_archived: false,
                    chat_type: Some(ChatType::Main),
                    parent_chat_id: None,
                    ..ChatListFilter::default()
                })?;

                let terminals = rx.list_workspace_terminals(&ws_write.id)?;
                let drafts = rx.list_workspace_drafts(&ws_write.id)?;
                let mcp_servers =
                    sort_mcp_servers(&rx.list_workspace_mcp_servers(&ws_write.id, &cipher)?);
                let repo_script_trusts = rx.list_workspace_repo_script_trusts(
                    &ws_write.id,
                    Some(WORKSPACE_PRETRUST_TARGET_KEY),
                )?;

                Ok(RestoredWorkspaceData {
                    workspace_id: ws_write.id,
                    chats,
                    terminals,
                    drafts,
                    mcp_servers,
                    repo_script_trusts,
                })
            })
            .await?;

        self.inner
            .chat_runtime
            .file_index()
            .invalidate(Some(&workspace.id));
        self.inner
            .chat_runtime
            .host_events()
            .emit(HostEvent::WorkspacesChanged);

        Ok(restored)
    }

    pub fn activate_workspace(&self, workspace_id: &WorkspaceId, updated_at_ms: u64) {
        let workspace_id = workspace_id.clone();
        self.inner.db.write_detached(move |db| {
            let _ = db.set_workspace_temporary(&workspace_id, false, updated_at_ms)?;
            Ok(())
        });
    }

    pub fn cleanup_temporary_workspaces_detached(&self) {
        self.inner.db.write_detached(move |db| {
            let _ = cleanup_temporary_workspaces_in_db(db)?;
            Ok(())
        });
    }

    pub async fn cleanup_temporary_workspaces(&self) -> Result<TemporaryWorkspacePurge> {
        let purge = self
            .inner
            .db
            .write(cleanup_temporary_workspaces_in_db)
            .await?;

        if purge.workspace_ids.is_empty() {
            return Ok(purge);
        }

        for workspace_id in &purge.workspace_ids {
            self.inner
                .chat_runtime
                .file_index()
                .invalidate(Some(workspace_id));
        }

        if let Some(registry) = self.terminal_registry() {
            for terminal_id in &purge.terminal_ids {
                registry.remove_and_shutdown(terminal_id);
            }
        }

        if !purge.chat_ids.is_empty() {
            let _ = self.prune_orphan_blobs().await;
        }

        Ok(purge)
    }

    pub fn reorder_workspaces(&self, workspace_ids: &[WorkspaceId]) {
        let workspace_ids = workspace_ids.to_vec();
        self.inner
            .db
            .write_detached(move |db| db.reorder_workspaces(&workspace_ids));
    }

    pub fn set_workspace_pinned(
        &self,
        workspace_id: &WorkspaceId,
        pinned: bool,
        updated_at_ms: u64,
        ordered_ids: &[WorkspaceId],
    ) {
        let workspace_id = workspace_id.clone();
        let ordered_ids = ordered_ids.to_vec();
        self.inner.db.write_detached(move |db| {
            let _ = db.set_workspace_pinned(&workspace_id, pinned, updated_at_ms)?;
            db.reorder_workspaces(&ordered_ids)
        });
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
    ) {
        if let Some(enabled) = preferences_patch
            .as_ref()
            .and_then(|patch| patch.monitor_external_session_changes)
        {
            self.inner
                .chat_runtime
                .set_external_sync_monitoring_enabled(enabled);
        }

        let now = now_ms();
        self.inner.db.write_detached(move |db| {
            patch_persisted_app_state(db, preferences_patch, desktop_ui_patch, now)
        });
    }

    pub fn load_full_transcript(
        &self,
        chat_id: &ChatId,
        cx: &App,
    ) -> impl Future<Output = Result<Vec<TranscriptItem>>> + 'static + use<> {
        let runtime = Arc::clone(&self.inner.chat_runtime);
        let db = self.inner.db.clone();
        let chat_id = chat_id.clone();

        let task = Tokio::spawn(cx, async move {
            if let Some(snapshot) = runtime.chat_snapshot(&chat_id, None) {
                return Ok(snapshot.items);
            }

            let _ = db.flush().await;

            let slice = db
                .read(move |db| {
                    db.get_transcript_slice(&chat_id, &TranscriptSliceFilter::default())
                })
                .await?;

            Ok(slice.items)
        });

        async move { task.await.context("load full transcript task failed")? }
    }

    pub fn load_history_page(
        &self,
        chat_id: &ChatId,
        before_seq: usize,
        page_size: usize,
        cx: &App,
    ) -> impl Future<Output = Result<PreparedHistoryPage>> + 'static + use<> {
        let runtime = Arc::clone(&self.inner.chat_runtime);
        let chat_id = chat_id.clone();

        let task = Tokio::spawn(cx, async move {
            let page = runtime
                .load_history_page_before(&chat_id, before_seq as i64, page_size)
                .await?;
            let start_index = page.cursor_start_index();
            let total_items = page.total_items;
            let prepared_items = PreparsedHistoryItems::new(page.items);

            Ok(PreparedHistoryPage {
                start_index,
                total_items,
                prepared_items,
            })
        });

        async move { task.await.context("load history page task failed")? }
    }

    pub fn outline(
        &self,
        chat_id: &ChatId,
        cx: &App,
    ) -> impl Future<Output = Result<ConversationOutline>> + 'static + use<> {
        let runtime = Arc::clone(&self.inner.chat_runtime);
        let chat_id = chat_id.clone();

        let task = Tokio::spawn(cx, async move { Ok(runtime.outline(&chat_id).await?) });
        async move { task.await.context("outline task failed")? }
    }

    pub fn load_recent_user_prompts(
        &self,
        chat_id: &ChatId,
        limit: usize,
        cx: &App,
    ) -> impl Future<Output = Result<Vec<String>>> + 'static + use<> {
        let runtime = Arc::clone(&self.inner.chat_runtime);
        let db = self.inner.db.clone();
        let chat_id = chat_id.clone();

        let task = Tokio::spawn(cx, async move {
            if let Some(prompts) = runtime.recent_user_prompts_if_active(&chat_id, limit) {
                return Ok(prompts);
            }
            Ok(db
                .read(move |db| db.get_recent_user_prompts(&chat_id, limit))
                .await?)
        });

        async move { task.await.context("load recent user prompts task failed")? }
    }

    /// Loads all history pages from `before_seq` back through `target_seq` in one batched result,
    /// upgrading legacy diffs and pre-parsing markdown blocks off the UI thread.
    pub fn load_history_through_seq(
        &self,
        chat_id: &ChatId,
        before_seq: usize,
        target_seq: usize,
        cx: &App,
    ) -> impl Future<Output = Result<PreparedHistoryPage>> + 'static + use<> {
        let db = self.inner.db.clone();
        let chat_id = chat_id.clone();

        let task = Tokio::spawn(cx, async move {
            let page = db
                .read(move |db| {
                    let mut pages: Vec<TranscriptPage> = Vec::new();
                    let mut cursor = before_seq as i64;
                    let mut total_items = before_seq;

                    while cursor > target_seq as i64 {
                        let page =
                            db.get_transcript_page_before(&chat_id, cursor, HISTORY_PAGE_SIZE)?;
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

                    ensure_items_diffs_precomputed(&mut combined);

                    Ok(TranscriptPage {
                        first_seq,
                        last_seq,
                        has_more_before,
                        total_items,
                        items: combined,
                    })
                })
                .await?;
            let start_index = page.cursor_start_index();

            let total_items = page.total_items;
            let prepared_items = PreparsedHistoryItems::new(page.items);

            Ok(PreparedHistoryPage {
                start_index,
                total_items,
                prepared_items,
            })
        });

        async move { task.await.context("load history through seq task failed")? }
    }
}

const REMOTE_IMAGE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REMOTE_IMAGE_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const REMOTE_IMAGE_MAX_REDIRECTS: usize = 5;

fn build_remote_image_http_client() -> reqwest::Client {
    let redirect_policy = RedirectPolicy::custom(|attempt| {
        if attempt.previous().len() >= REMOTE_IMAGE_MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }

        let scheme = attempt.url().scheme();

        if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
            attempt.follow()
        } else {
            attempt.error("unsupported redirect scheme")
        }
    });

    reqwest::Client::builder()
        .user_agent(format!("{APP_NAME}/{APP_VERSION}"))
        .connect_timeout(REMOTE_IMAGE_CONNECT_TIMEOUT)
        .timeout(REMOTE_IMAGE_REQUEST_TIMEOUT)
        .redirect(redirect_policy)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

fn fetch_remote_image_bytes(
    raw_url: &str,
    client: &reqwest::Client,
    handle: &TokioHandle,
) -> result::Result<LoadedImageBytes, String> {
    let trimmed = raw_url.trim();
    let lower = trimmed.to_ascii_lowercase();

    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return Err("Only http:// and https:// image URLs are supported".to_string());
    }

    let client = client.clone();
    let url = trimmed.to_string();

    let fut = async move {
        let mut response = client
            .get(&url)
            .header(
                ACCEPT,
                "image/avif,image/webp,image/png,image/jpeg,image/gif,image/svg+xml,image/*;q=0.8",
            )
            .send()
            .await
            .map_err(|err| format!("Failed to fetch image: {err}"))?;
        let status = response.status();

        if !status.is_success() {
            return Err(format!("Image server returned HTTP {}", status.as_u16()));
        }
        if let Some(declared_len) = response.content_length()
            && declared_len > MAX_REMOTE_IMAGE_FILE_BYTES
        {
            return Err(format!(
                "Remote image exceeds {} MiB size limit",
                MAX_REMOTE_IMAGE_FILE_BYTES / (1024 * 1024)
            ));
        }

        let header_content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|val| val.to_str().ok())
            .map(|val| val.split(';').next().unwrap_or(val).trim().to_string())
            .filter(|val| !val.is_empty());

        let mut bytes = Vec::new();

        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|err| format!("Failed to read image response: {err}"))?
        {
            if (bytes.len() as u64).saturating_add(chunk.len() as u64) > MAX_REMOTE_IMAGE_FILE_BYTES
            {
                return Err(format!(
                    "Remote image exceeds {} MiB size limit",
                    MAX_REMOTE_IMAGE_FILE_BYTES / (1024 * 1024)
                ));
            }

            bytes.extend_from_slice(&chunk);
        }

        if bytes.is_empty() {
            return Err("Remote image response was empty".to_string());
        }

        let detected = detect_media_type_from_bytes_and_path(&bytes, None);
        let header_is_image = header_content_type
            .as_deref()
            .is_some_and(|mime| mime.to_ascii_lowercase().starts_with("image/"));

        let media_type = match (detected, header_is_image) {
            (Some(mime), _) => Some(mime),
            (None, true) => header_content_type,
            (None, false) => {
                return Err("Remote URL did not return a supported image".to_string());
            }
        };

        Ok(LoadedImageBytes {
            bytes,
            media_type,
            reveal_path: None,
            file_stamp: None,
        })
    };

    if TokioHandle::try_current().is_ok() {
        block_in_place(|| handle.block_on(fut))
    } else {
        handle.block_on(fut)
    }
}

/// Reads a bounded local image file off the UI thread for `nmd_chat_ui::ImageByteLoader`.
fn read_local_image_file(path: &Path) -> result::Result<LoadedImageBytes, String> {
    if let Some(raw) = path.to_str()
        && is_blocked_network_or_device_path(raw)
    {
        return Err("Network or device image paths are not allowed".to_string());
    }

    let link_meta =
        fs::symlink_metadata(path).map_err(|err| format!("Could not read file: {err}"))?;

    if !link_meta.file_type().is_file() && !link_meta.file_type().is_symlink() {
        return Err("Target path is not a regular file".to_string());
    }

    let meta = fs::metadata(path).map_err(|err| format!("Could not read file: {err}"))?;

    if !meta.is_file() {
        return Err("Target path is not a regular file".to_string());
    }
    if meta.len() > MAX_LOCAL_IMAGE_FILE_BYTES {
        return Err(format!(
            "Image exceeds {} MiB size limit",
            MAX_LOCAL_IMAGE_FILE_BYTES / (1024 * 1024)
        ));
    }

    let file_stamp = local_file_stamp_from_metadata(&meta);

    let bytes = fs::read(path).map_err(|err| format!("Could not read image: {err}"))?;

    let media_type = detect_media_type_from_bytes_and_path(&bytes, Some(path));

    Ok(LoadedImageBytes {
        bytes,
        media_type,
        reveal_path: Some(path.to_path_buf()),
        file_stamp,
    })
}

/// Resolves the platform user-data directory, respecting `NMD_DATA_DIR` for isolated profiles.
pub fn resolve_data_dir() -> PathBuf {
    dirs::resolve_data_dir("NMD_DATA_DIR", "NiuMaDev")
}

pub fn now_ms() -> u64 {
    nmd_base::now_ms()
}
