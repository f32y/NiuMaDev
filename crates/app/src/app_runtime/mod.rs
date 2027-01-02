//! Single-process bridge connecting the GPUI foreground thread to SQLite storage and
//! the Tokio-hosted `ChatRuntime`.

pub use nmd_base::now_ms;

pub use self::remote_peers::{
    DesktopRemoteClientManager, DesktopRemotePeerEntry, DesktopRemotePeersSnapshot,
    RemoteBotAutomationUpsertParams, RemoteBotCreateParams, RemoteBotUpdateParams,
};

mod bots;
mod chat_ops;
mod external_sessions;
mod media_loader;
mod providers_mcp;
mod remote_peers;
mod session_startup;
mod workspace_trust;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Display;
use std::future::Future;
use std::hash::Hash;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use std::{fs, result};

use anyhow::{Context as _, Result, anyhow};
use gpui::{App, AppContext, AsyncApp, BackgroundExecutor, Global};
use gpui_tokio::{JoinError, Tokio, run_blocking};
use nmd_base::FieldUpdate;
use nmd_base::error::DomainErrorCode;
use nmd_base::id::{BlobId, ChatId, ProviderId, SubagentId, TerminalId, WorkspaceId};
use nmd_bot::{AutomationSchedulerService, BotRuntimeService};
use nmd_chat::error::ChatError;
#[cfg(test)]
use nmd_chat::external_sessions::ExternalScanRootsOverride;
use nmd_chat::harness::{HarnessRegistry, HarnessRegistryInit};
use nmd_chat::mcp::BuiltinToolProvider;
use nmd_chat::provider_ops::PendingChatOptions;
use nmd_chat::runtime::{
    AgentClientFactory, ChatRuntime, ChatRuntimeConfig, ClientIdentity, CommitMode,
    ensure_default_providers_in_db,
};
use nmd_chat::workspace::{WORKSPACE_PRETRUST_TARGET_KEY, sort_mcp_servers};
use nmd_chat::{DEFAULT_COALESCE_MS, SubagentStreamHandle, ensure_items_diffs_precomputed};
use nmd_chat_ui::{PreparsedChatSnapshot, PreparsedHistoryItems};
use nmd_platform::dirs;
use nmd_platform::memory::{MemorySnapshot, read_process_memory};
use nmd_protocol::chat::{
    ChatConfigOption, ChatDelta, ChatSnapshot, ConversationOutline, FileReference,
    StoredComposerDraft, SubagentSummary, TranscriptItem,
};
use nmd_protocol::provider::DiscoveredProviderModel;
use nmd_protocol::workspace::ChatType;
use nmd_remote::{RemoteDelegationMcpProvider, RemoteHostService};
use nmd_storage::blob_store::{BlobPruneResult, BlobStore, BlobStoreStats};
use nmd_storage::error::StorageError;
use nmd_storage::html_render_store::HtmlRenderStore;
use nmd_storage::mcp::{McpServerConfig, PersistedMcpApprovals};
use nmd_storage::preferences::AppPreferencesUpdate;
use nmd_storage::provider::{ProviderConfig, ProviderEnvVar};
use nmd_storage::records::{
    ChatListFilter, ChatRecord, RepoScriptTrustRecord, StorageStats, TerminalRecord,
    TranscriptPage, TranscriptSliceFilter, WorkspaceConfig,
};
use nmd_storage::secret_cipher::{SecretCipher, load_or_create_secret_key};
use nmd_storage::theme::CustomThemeFile;
use nmd_storage::theme_store::ThemeStore;
use nmd_storage::{
    CoalesceKey, Database, DbRead, DbWrite, TemporaryWorkspacePurge, migrate_file_if_needed,
};
use nmd_terminal::TerminalRuntimeRegistry;
use parking_lot::Mutex;
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{Mutex as AsyncMutex, broadcast};
use tokio::time::timeout;
use tracing::warn;

use crate::app_identity::{APP_KEYRING_IDENTITY, APP_NAME, APP_VERSION};
use crate::app_state::{
    DESKTOP_UI_STATE_KEY, DesktopUiState, DesktopUiStateUpdate, PersistedAppState,
};
use crate::memory_diagnostics::{
    MainThreadMemoryInput, TabMemorySnapshot, sample_tab_memory_blocking,
};
use crate::window::PersistedWindowBounds;

pub const DEFAULT_HISTORY_TAIL_SIZE: usize = 100;
pub const HISTORY_PAGE_SIZE: usize = 200;
pub const DATABASE_FILE_NAME: &str = "nmd.sqlite";
pub const LEGACY_DATABASE_FILE_NAME: &str = "niumadev.sqlite";

const REMOTE_HOST_STARTING_ERR: &str = "Remote host is still starting";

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
pub struct AttachedChat {
    pub prepared_snapshot: PreparsedChatSnapshot,
    pub patches_rx: broadcast::Receiver<ChatDelta>,
}

/// Result of asynchronously recovering a lagged or gapped chat stream off the UI thread.
pub enum RecoveredChatStream {
    Patches(Vec<ChatDelta>),
    Snapshot(Box<AttachedChat>),
}

/// Paginated history batch with markdown blocks pre-parsed off the UI thread.
pub struct PreparedHistoryPage {
    pub start_index: usize,
    pub has_more_before: bool,
    pub total_items: usize,
    pub prepared_items: PreparsedHistoryItems,
}

impl PreparedHistoryPage {
    fn from_page(page: TranscriptPage) -> Self {
        let start_index = page
            .first_seq
            .map_or_else(|| page.cursor_start_index(), |seq| seq.max(0) as usize);
        let has_more_before = page.has_more_before;
        let total_items = page.total_items;

        Self {
            start_index,
            has_more_before,
            total_items,
            prepared_items: PreparsedHistoryItems::new(page.items),
        }
    }

    pub(super) fn from_snapshot(snapshot: ChatSnapshot) -> Self {
        let start_index = snapshot.cursor.start_index;
        let has_more_before = start_index > 0;
        let total_items = snapshot.cursor.total_items;

        Self {
            start_index,
            has_more_before,
            total_items,
            prepared_items: PreparsedHistoryItems::new(snapshot.items),
        }
    }
}

/// Attached live or dormant read-only subagent stream held by `SubagentSheet`.
pub struct OpenedSubagent {
    pub subagent_id: SubagentId,
    pub summary: SubagentSummary,
    pub prepared_view: PreparsedChatSnapshot,
    pub handle: SubagentStreamHandle,
}

/// Initial persisted desktop state loaded synchronously on startup before the first frame.
#[derive(Clone, Debug)]
pub struct ShellStateSnapshot {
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

/// Persisted child records reloaded when a previously soft-removed workspace is added again.
#[derive(Clone, Debug)]
pub struct RestoredWorkspaceData {
    pub workspace_id: WorkspaceId,
    pub chats: Vec<ChatRecord>,
    pub terminals: Vec<TerminalRecord>,
    pub drafts: BTreeMap<ChatId, StoredComposerDraft>,
    pub mcp_servers: Vec<McpServerConfig>,
    pub repo_script_trusts: Vec<RepoScriptTrustRecord>,
}

struct StartupDbSnapshot {
    state: ShellStateSnapshot,
    persisted_mcp_approvals: PersistedMcpApprovals,
    purge: TemporaryWorkspacePurge,
}

/// Snapshot of active, bot-home, and soft-removed workspaces loaded off-thread for sync.
pub struct WorkspacesSnapshot {
    pub workspaces: Vec<WorkspaceConfig>,
    pub bot_home_workspaces: Vec<WorkspaceConfig>,
    pub removed_workspaces: Vec<WorkspaceConfig>,
}

/// Snapshot of redacted providers, global env, and model caches loaded off-thread for sync.
pub struct ProvidersSnapshot {
    pub providers: Vec<ProviderConfig>,
    pub global_env: Vec<ProviderEnvVar>,
    pub model_caches: BTreeMap<ProviderId, Vec<DiscoveredProviderModel>>,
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
    bot_lifecycle_lock: AsyncMutex<()>,
    bots_enabled: AtomicBool,
    remote_host: Mutex<Option<RemoteHostService>>,
    remote_peers: Mutex<Option<DesktopRemoteClientManager>>,
    initial_shell_state: Mutex<Option<ShellStateSnapshot>>,
    saved_window_bounds: Option<PersistedWindowBounds>,
    startup_purge_needs_blob_prune: AtomicBool,
    pending_options: Mutex<HashMap<ChatId, PendingChatOptions>>,
    chat_start_locks: Mutex<HashMap<ChatId, Arc<AsyncMutex<()>>>>,
    provider_option_templates: ProviderOptionTemplateCache,
    #[cfg(test)]
    external_scan_roots_override: Mutex<Option<ExternalScanRootsOverride>>,
}

/// Runs a fallible Tokio future off GPUI's main thread and returns a `'static` future for callers.
pub(crate) fn call_tokio<T, F>(
    cx: &App,
    join_err_label: &'static str,
    fut: F,
) -> impl Future<Output = Result<T>> + 'static + use<T, F>
where
    T: Send + 'static,
    F: Future<Output = Result<T>> + Send + 'static,
{
    let task = Tokio::spawn(cx, fut);
    async move { task.await.context(join_err_label)? }
}

/// Runs a future on Tokio and delivers the joined value (transformed by `on_join`) on GPUI's
/// foreground executor.
pub(crate) fn bridge_tokio<T, R>(
    cx: &mut App,
    fut: impl Future<Output = T> + Send + 'static,
    on_join: impl FnOnce(result::Result<T, JoinError>) -> R + 'static,
    on_result: impl FnOnce(R, &mut AsyncApp) + 'static,
) where
    T: Send + 'static,
{
    let task = Tokio::spawn(cx, fut);
    cx.spawn(async move |cx| on_result(on_join(task.await), cx))
        .detach();
}

/// Runs a fallible Tokio future and delivers `Result<T, E>` on GPUI's foreground executor.
pub(crate) fn bridge_tokio_err<T, E>(
    cx: &mut App,
    fut: impl Future<Output = result::Result<T, E>> + Send + 'static,
    on_join_err: impl FnOnce(JoinError) -> E + 'static,
    on_result: impl FnOnce(result::Result<T, E>, &mut AsyncApp) + 'static,
) where
    T: Send + 'static,
    E: Send + 'static,
{
    bridge_tokio(
        cx,
        fut,
        |res| res.unwrap_or_else(|err| Err(on_join_err(err))),
        on_result,
    );
}

/// Runs a CPU or blocking-I/O future on GPUI's background executor and delivers the result on the
/// foreground executor.
pub(crate) fn bridge_bg<T: Send + 'static>(
    cx: &mut App,
    fut: impl Future<Output = T> + Send + 'static,
    on_result: impl FnOnce(T, &mut AsyncApp) + 'static,
) {
    let task = cx.background_spawn(fut);
    cx.spawn(async move |cx| on_result(task.await, cx)).detach();
}

async fn shutdown_with_timeout(fut: impl Future<Output = ()>) {
    if TokioHandle::try_current().is_ok() {
        let _ = timeout(Duration::from_secs(5), fut).await;
    } else {
        fut.await;
    }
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

fn update_persisted_app_state(
    db: &mut DbWrite<'_>,
    preferences_patch: Option<AppPreferencesUpdate>,
    desktop_ui_patch: Option<DesktopUiStateUpdate>,
    updated_at_ms: u64,
) -> Result<(), StorageError> {
    db.transaction(|tx| {
        if let Some(patch) = preferences_patch {
            let _ = tx.update_preferences(patch, updated_at_ms)?;
        }

        if let Some(patch) = desktop_ui_patch {
            let _ = tx.update_app_state_json(
                DESKTOP_UI_STATE_KEY,
                DesktopUiState::default(),
                updated_at_ms,
                |ui| ui.apply_update(patch),
            )?;
        }

        Ok(())
    })
}

fn clear_if_removed<Id: Eq + Hash>(
    current: &Option<Id>,
    removed: &HashSet<&Id>,
    slot: &mut FieldUpdate<Id>,
    changed: &mut bool,
) {
    if current.as_ref().is_some_and(|id| removed.contains(id)) {
        *slot = FieldUpdate::Clear;
        *changed = true;
    }
}

fn cleanup_temporary_workspaces_in_db(
    db: &mut DbWrite<'_>,
) -> Result<TemporaryWorkspacePurge, StorageError> {
    let purge = db.delete_temporary_workspaces()?;

    if !purge.workspace_ids.is_empty()
        && let Ok(ui) = load_desktop_ui_state(&db.read())
    {
        let removed_ws: HashSet<&WorkspaceId> = purge.workspace_ids.iter().collect();
        let removed_chats: HashSet<&ChatId> = purge.chat_ids.iter().collect();
        let removed_terms: HashSet<&TerminalId> = purge.terminal_ids.iter().collect();
        let mut patch = DesktopUiStateUpdate::default();
        let mut changed = false;

        clear_if_removed(
            &ui.active_workspace_id,
            &removed_ws,
            &mut patch.active_workspace_id,
            &mut changed,
        );

        clear_if_removed(
            &ui.active_chat_id,
            &removed_chats,
            &mut patch.active_chat_id,
            &mut changed,
        );

        clear_if_removed(
            &ui.active_terminal_id,
            &removed_terms,
            &mut patch.active_terminal_id,
            &mut changed,
        );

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
            let _ = update_persisted_app_state(db, None, Some(patch), now_ms());
        }
    }

    Ok(purge)
}

fn load_shell_state_from_db(
    db: DbRead<'_>,
    cipher: &SecretCipher,
) -> Result<ShellStateSnapshot, StorageError> {
    let persisted_app_state = load_persisted_app_state(&db)?;
    let bots_enabled = persisted_app_state.preferences.bots_enabled;

    let chats = db.list_chats(&ChatListFilter {
        workspace_id: None,
        include_archived: false,
        include_bot_homes: bots_enabled,
        chat_type: Some(ChatType::Main),
        parent_chat_id: None,
    })?;

    let bot_home_workspaces = if bots_enabled {
        db.list_bot_home_workspaces()?
    } else {
        Vec::new()
    };

    Ok(ShellStateSnapshot {
        workspaces: db.list_workspaces()?,
        bot_home_workspaces,
        removed_workspaces: db.list_removed_workspaces()?,
        providers: db.list_providers_redacted()?,
        global_env: db.get_global_env_redacted()?,
        provider_model_caches: db.list_provider_model_caches()?,
        chats,
        terminals: db.list_terminals()?,
        persisted_app_state,
        custom_themes: Vec::new(),
        mcp_servers: sort_mcp_servers(&db.list_mcp_servers(cipher)?),
        repo_script_trusts: db.list_repo_script_trusts(Some(WORKSPACE_PRETRUST_TARGET_KEY))?,
    })
}

fn build_app_harness_registry() -> Arc<HarnessRegistry> {
    nmd_agent_backends::builtin_registry(HarnessRegistryInit {
        client_identity: ClientIdentity::new(APP_NAME, APP_VERSION),
    })
}

fn init_startup_db_state(
    db: &mut DbWrite<'_>,
    cipher: &SecretCipher,
    harnesses: &HarnessRegistry,
) -> Result<StartupDbSnapshot, StorageError> {
    ensure_default_providers_in_db(db, harnesses)?;

    // Purge any temporary workspaces left behind by an earlier crash or forced exit before
    // loading the shell state so ephemeral directories never survive across restarts.
    let purge = cleanup_temporary_workspaces_in_db(db).unwrap_or_else(|err| {
        warn!(
            ?err,
            "failed to purge stale temporary workspaces on startup"
        );
        TemporaryWorkspacePurge::default()
    });

    let persisted_mcp_approvals = db.read().get_mcp_approvals()?;
    let state = load_shell_state_from_db(db.read(), cipher)?;

    Ok(StartupDbSnapshot {
        state,
        persisted_mcp_approvals,
        purge,
    })
}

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
        let harnesses = build_app_harness_registry();
        let cipher_for_init = Arc::clone(&cipher);
        let harnesses_for_init = Arc::clone(&harnesses);
        let (db, startup) = Database::open_with_init(&db_path, move |db| {
            init_startup_db_state(db, &cipher_for_init, &harnesses_for_init)
        })
        .with_context(|| format!("failed to open SQLite database {}", db_path.display()))?;

        Self::open_stores_and_build(
            Some(data_dir.clone()),
            &data_dir,
            None,
            db,
            startup,
            cipher,
            harnesses,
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
        let harnesses = build_app_harness_registry();
        let cipher_for_init = Arc::clone(&cipher);
        let harnesses_for_init = Arc::clone(&harnesses);
        let (db, startup) = Database::open_in_memory_with_init(move |db| {
            init_startup_db_state(db, &cipher_for_init, &harnesses_for_init)
        })
        .context("failed to open in-memory SQLite")?;

        Self::open_stores_and_build(
            None,
            scratch_dir,
            Some(scratch_dir.join("agent-home")),
            db,
            startup,
            cipher,
            harnesses,
            client_factory,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn open_stores_and_build(
        data_dir: Option<PathBuf>,
        storage_root: &Path,
        trust_agent_home: Option<PathBuf>,
        db: Database,
        mut startup: StartupDbSnapshot,
        cipher: Arc<SecretCipher>,
        harnesses: Arc<HarnessRegistry>,
        client_factory: Option<Arc<dyn AgentClientFactory>>,
    ) -> Result<Self> {
        let blobs = Arc::new(
            BlobStore::open(storage_root.join("blobs"))
                .context("failed to open blob store directory")?,
        );
        let html_renders = Arc::new(
            HtmlRenderStore::open(storage_root.join("html-renders"))
                .context("failed to open html render store directory")?,
        );
        let themes = ThemeStore::open(storage_root.join("themes"));
        let bots_root = storage_root.join("bots");
        let has_custom_client_factory = client_factory.is_some();

        startup.state.custom_themes = themes.list_custom_themes();
        let saved_window_bounds = startup.state.persisted_app_state.desktop_ui.window_bounds;
        let prefs = &startup.state.persisted_app_state.preferences;
        let bots_enabled = prefs.bots_enabled;
        let startup_purge_needs_blob_prune = !startup.purge.chat_ids.is_empty();

        let mut config = ChatRuntimeConfig::new(
            db.clone(),
            Arc::clone(&blobs),
            Arc::clone(&html_renders),
            harnesses,
        );
        config.cipher = Arc::clone(&cipher);
        config.client_factory = client_factory;
        config.coalesce_ms = DEFAULT_COALESCE_MS;
        config.discover_mcp_bridge_binary = true;
        config.debug_log_dir = data_dir.as_ref().map(|dir| dir.join("logs"));
        config.initial_mcp_approvals = Some(startup.persisted_mcp_approvals);

        config.initial_external_sync_monitoring_enabled =
            Some(prefs.monitor_external_session_changes);
        config.initial_mcp_shared_idle_shutdown = Some(prefs.mcp_shared_idle_shutdown);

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
                bot_lifecycle_lock: AsyncMutex::new(()),
                bots_enabled: AtomicBool::new(bots_enabled),
                remote_host: Mutex::new(None),
                remote_peers: Mutex::new(None),
                initial_shell_state: Mutex::new(Some(startup.state)),
                saved_window_bounds,
                startup_purge_needs_blob_prune: AtomicBool::new(startup_purge_needs_blob_prune),
                pending_options: Mutex::new(HashMap::new()),
                chat_start_locks: Mutex::new(HashMap::new()),
                provider_option_templates: Mutex::new(HashMap::new()),
                #[cfg(test)]
                external_scan_roots_override: Mutex::new(None),
            }),
        })
    }

    pub fn harnesses(&self) -> &Arc<HarnessRegistry> {
        self.inner.chat_runtime.harnesses()
    }

    pub(crate) fn db(&self) -> &Database {
        &self.inner.db
    }

    pub(crate) fn chat_runtime_ref(&self) -> &Arc<ChatRuntime> {
        &self.inner.chat_runtime
    }

    pub fn themes(&self) -> &ThemeStore {
        &self.inner.themes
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

        self.inner.bots_enabled.store(false, Ordering::Release);
        self.stop_bot_services_in_tokio().await;

        if let Some(peers) = self.inner.remote_peers.lock().take() {
            peers.shutdown();
        }
        if let Some(host) = self.inner.remote_host.lock().take() {
            host.shutdown();
        }

        shutdown_with_timeout(self.inner.chat_runtime.shutdown()).await;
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
            .map_err(|err| anyhow!("blocking task failed: {err}"))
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

    pub(crate) fn call_runtime<T, E, F, Fut>(
        &self,
        cx: &App,
        op: F,
    ) -> impl Future<Output = Result<T>> + 'static + use<T, E, F, Fut>
    where
        T: Send + 'static,
        E: Into<anyhow::Error> + Send + 'static,
        F: FnOnce(Arc<ChatRuntime>) -> Fut + Send + 'static,
        Fut: Future<Output = result::Result<T, E>> + Send + 'static,
    {
        let runtime = Arc::clone(&self.inner.chat_runtime);
        call_tokio(cx, "runtime task failed", async move {
            op(runtime).await.map_err(Into::into)
        })
    }

    pub(crate) fn call_runtime_flushed<T, E, F, Fut>(
        &self,
        cx: &App,
        op: F,
    ) -> impl Future<Output = Result<T>> + 'static + use<T, E, F, Fut>
    where
        T: Send + 'static,
        E: Into<anyhow::Error> + Send + 'static,
        F: FnOnce(Arc<ChatRuntime>) -> Fut + Send + 'static,
        Fut: Future<Output = result::Result<T, E>> + Send + 'static,
    {
        let db = self.inner.db.clone();
        let runtime = Arc::clone(&self.inner.chat_runtime);

        call_tokio(cx, "runtime task failed", async move {
            let _ = db.flush().await;
            op(runtime).await.map_err(Into::into)
        })
    }

    pub(crate) fn bridge_ready_runtime<T, E, F, Fut>(
        &self,
        cx: &mut App,
        join_err_label: &'static str,
        on_not_ready: impl FnOnce() -> result::Result<T, String> + Send + 'static,
        op: F,
        on_result: impl FnOnce(result::Result<T, String>, &mut AsyncApp) + 'static,
    ) where
        T: Send + 'static,
        E: Display + 'static,
        F: FnOnce(Arc<ChatRuntime>) -> Fut + Send + 'static,
        Fut: Future<Output = result::Result<T, E>> + Send + 'static,
    {
        let runtime = self.chat_runtime();

        bridge_tokio_err(
            cx,
            async move {
                let Some(runtime) = runtime else {
                    return on_not_ready();
                };
                op(runtime).await.map_err(|err| err.to_string())
            },
            move |err| format!("{join_err_label}: {err}"),
            on_result,
        );
    }

    pub(crate) fn db_write_detached<T>(
        &self,
        f: impl FnOnce(&mut DbWrite<'_>) -> result::Result<T, StorageError> + Send + 'static,
    ) {
        self.inner.db.write_detached(move |db| {
            let _ = f(db)?;
            Ok(())
        });
    }

    pub(crate) fn db_write_coalesced<T>(
        &self,
        key: CoalesceKey,
        f: impl FnOnce(&mut DbWrite<'_>) -> result::Result<T, StorageError> + Send + 'static,
    ) {
        self.inner.db.write_coalesced(key, move |db| {
            let _ = f(db)?;
            Ok(())
        });
    }

    pub fn load_workspaces_snapshot(
        &self,
        cx: &App,
    ) -> impl Future<Output = Result<WorkspacesSnapshot>> + 'static {
        let bots_enabled = self.bots_enabled();

        self.call_runtime(cx, move |rt| async move {
            rt.db()
                .read(move |rx| {
                    Ok(WorkspacesSnapshot {
                        workspaces: rx.list_workspaces()?,
                        bot_home_workspaces: if bots_enabled {
                            rx.list_bot_home_workspaces()?
                        } else {
                            Vec::new()
                        },
                        removed_workspaces: rx.list_removed_workspaces()?,
                    })
                })
                .await
        })
    }

    pub fn load_providers_snapshot(
        &self,
        cx: &App,
    ) -> impl Future<Output = Result<ProvidersSnapshot>> + 'static {
        self.call_runtime(cx, |rt| async move {
            rt.db()
                .read(|rx| {
                    Ok(ProvidersSnapshot {
                        providers: rx.list_providers_redacted()?,
                        global_env: rx.get_global_env_redacted()?,
                        model_caches: rx.list_provider_model_caches()?,
                    })
                })
                .await
        })
    }

    pub fn load_open_main_chats_snapshot(
        &self,
        cx: &App,
    ) -> impl Future<Output = Result<Vec<ChatRecord>>> + 'static {
        let include_bot_homes = self.bots_enabled();

        self.call_runtime_flushed(cx, move |rt| async move {
            rt.db()
                .read(move |rx| {
                    rx.list_chats(&ChatListFilter {
                        workspace_id: None,
                        include_archived: false,
                        include_bot_homes,
                        chat_type: Some(ChatType::Main),
                        parent_chat_id: None,
                    })
                })
                .await
        })
    }

    pub fn remote_host(&self) -> Option<RemoteHostService> {
        self.inner.remote_host.lock().clone()
    }

    pub fn remote_peers(&self) -> Option<DesktopRemoteClientManager> {
        self.inner.remote_peers.lock().clone()
    }

    pub(crate) fn call_remote_host<T, E, F, Fut>(
        &self,
        cx: &App,
        op: F,
    ) -> impl Future<Output = result::Result<T, String>> + 'static + use<T, E, F, Fut>
    where
        T: Send + 'static,
        E: Display + 'static,
        F: FnOnce(RemoteHostService) -> Fut + Send + 'static,
        Fut: Future<Output = result::Result<T, E>> + Send + 'static,
    {
        let host = self.remote_host();
        let task = Tokio::spawn(cx, async move {
            let host = host.ok_or_else(|| REMOTE_HOST_STARTING_ERR.to_string())?;
            op(host).await.map_err(|err| err.to_string())
        });
        async move { task.await.map_err(|err| err.to_string())? }
    }

    pub(super) fn invalidate_provider_pools_async(
        &self,
        provider_id: Option<ProviderId>,
        cx: &App,
    ) {
        let runtime = Arc::clone(&self.inner.chat_runtime);
        Tokio::handle(cx).spawn(async move {
            runtime
                .invalidate_provider_pools(provider_id.as_ref())
                .await;
        });
    }

    pub fn blob_store(&self) -> &Arc<BlobStore> {
        &self.inner.blobs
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

        bridge_tokio(
            cx,
            async move {
                runtime
                    .file_index()
                    .resolve_file_ref(&workspace, &raw_path)
                    .await
            },
            |res| res.ok().flatten(),
            on_result,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_db_backfill_loop(
        &self,
        started_flag: &AtomicBool,
        cx: &App,
        batch_size: usize,
        pause: Duration,
        label: &'static str,
        is_pending: fn(DbRead<'_>) -> result::Result<bool, StorageError>,
        run_batch: fn(&mut DbWrite<'_>, usize) -> result::Result<bool, StorageError>,
    ) {
        if started_flag.swap(true, Ordering::AcqRel) {
            return;
        }

        let db = self.inner.db.clone();
        let bg = cx.background_executor().clone();
        let timer_bg = bg.clone();

        bg.spawn(async move {
            loop {
                match db.read(is_pending).await {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(error) => {
                        warn!(%error, backfill = label, "background backfill check failed");
                        break;
                    }
                }

                match db.write(move |db| run_batch(db, batch_size)).await {
                    Ok(true) => break,
                    Ok(false) => timer_bg.timer(pause).await,
                    Err(error) => {
                        warn!(%error, backfill = label, "background backfill batch failed");
                        break;
                    }
                }
            }
        })
        .detach();
    }

    /// Starts the one-time background incremental Chat Recap stats backfill for pre-v14 databases.
    pub fn start_recap_stats_backfill(&self, cx: &App) {
        self.spawn_db_backfill_loop(
            &self.inner.recap_backfill_started,
            cx,
            120,
            Duration::from_millis(25),
            "chat_recap",
            |db| db.is_recap_stats_backfill_pending(),
            |db, batch_size| Ok(db.backfill_recap_stats_batch(batch_size)?.done),
        );
    }

    fn start_search_index_backfill(&self, cx: &App) {
        self.spawn_db_backfill_loop(
            &self.inner.search_backfill_started,
            cx,
            40,
            Duration::from_millis(35),
            "search_index",
            |db| db.is_search_index_backfill_pending(),
            |db, batch_size| Ok(db.backfill_search_index_batch(batch_size)?.done),
        );
    }

    /// Starts async background services (`BuiltinMcpServer`, `RemoteHostService`) on Tokio
    /// without blocking initial window paint.
    pub fn boot_async_runtime(
        &self,
        cx: &mut App,
        on_finished: impl FnOnce(Result<(), String>, &mut AsyncApp) + 'static,
    ) {
        if self.inner.runtime_services_ready.load(Ordering::Acquire) {
            cx.spawn(async move |cx| on_finished(Ok(()), cx)).detach();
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
        let bridge_for_bots = self.clone();
        let bg_for_prune = cx.background_executor().clone();

        bridge_tokio_err(
            cx,
            async move {
                if needs_blob_prune {
                    let _ = bridge_for_prune.prune_orphan_blobs(&bg_for_prune).await;
                }

                runtime.start_services().await.map_err(|e| e.to_string())?;

                bridge_for_bots.sync_bot_services_in_tokio().await;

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

                if let (Some(host), Some(bot_service)) =
                    (remote_host.as_ref(), bridge_for_bots.bot_service())
                {
                    host.set_bot_services(
                        Some(bot_service),
                        bridge_for_bots.automation_scheduler(),
                    );
                }

                let remote_peers = match remote_host.as_ref() {
                    Some(host) => DesktopRemoteClientManager::start(
                        host.clone(),
                        bridge_for_bots.inner.db.clone(),
                        Arc::clone(&bridge_for_bots.inner.cipher),
                        !in_memory_mode,
                    )
                    .await
                    .ok(),
                    None => None,
                };

                if let Some(peers) = remote_peers.as_ref() {
                    let provider: Arc<dyn BuiltinToolProvider> =
                        Arc::new(RemoteDelegationMcpProvider::new(Arc::new(peers.clone())));
                    runtime.register_builtin_tool_provider(provider);
                }

                Ok((remote_host, remote_peers))
            },
            |err| format!("Tokio runtime join error: {err}"),
            move |outcome, cx| {
                let final_res = outcome.map(|(remote_host, remote_peers)| {
                    *bridge.inner.remote_host.lock() = remote_host;
                    *bridge.inner.remote_peers.lock() = remote_peers;
                    bridge
                        .inner
                        .runtime_services_ready
                        .store(true, Ordering::Release);
                });
                on_finished(final_res, cx);
            },
        );
    }

    /// Consumes the one-shot startup shell state snapshot captured when the database was opened.
    pub fn take_initial_shell_state(&self) -> Result<ShellStateSnapshot> {
        self.inner
            .initial_shell_state
            .lock()
            .take()
            .context("startup shell state snapshot was already consumed")
    }

    async fn reload_shell_state_db(&self) -> Result<ShellStateSnapshot> {
        let _ = self.inner.db.flush().await;
        let cipher = Arc::clone(&self.inner.cipher);

        let state = self
            .inner
            .db
            .read(move |db| load_shell_state_from_db(db, &cipher))
            .await?;

        self.inner.bots_enabled.store(
            state.persisted_app_state.preferences.bots_enabled,
            Ordering::Release,
        );

        Ok(state)
    }

    /// Asynchronously reloads persisted shell state after flushing pending writes without
    /// re-opening SQLite or re-reading OS keyring secrets (used by macOS `on_reopen`).
    pub async fn reload_shell_state(&self, bg: &BackgroundExecutor) -> Result<ShellStateSnapshot> {
        let mut state = self.reload_shell_state_db().await?;
        let inner = Arc::clone(&self.inner);
        state.custom_themes = bg
            .spawn(async move { inner.themes.list_custom_themes() })
            .await;
        Ok(state)
    }

    /// Asynchronously reloads persisted state after flushing pending writes (used by tests).
    #[cfg(test)]
    pub async fn reload_shell_state_for_test(&self) -> Result<ShellStateSnapshot> {
        let mut state = self.reload_shell_state_db().await?;
        state.custom_themes = self.inner.themes.list_custom_themes();
        Ok(state)
    }

    /// Re-populates the cached startup shell state snapshot after tests seed SQLite directly before
    /// mounting `MainView`.
    #[cfg(test)]
    pub async fn refresh_initial_shell_state_for_test(&self) -> Result<()> {
        let state = self.reload_shell_state_for_test().await?;
        *self.inner.initial_shell_state.lock() = Some(state);
        Ok(())
    }

    pub fn load_saved_window_bounds(&self) -> Option<PersistedWindowBounds> {
        self.inner.saved_window_bounds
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

                (
                    blobs,
                    active_terminal_ptys,
                    terminal_blocks_bytes,
                    read_process_memory(),
                )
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
        Arc::clone(
            self.inner
                .terminal_registry
                .get_or_init(|| Arc::new(TerminalRuntimeRegistry::new(Tokio::handle(cx)))),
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

    async fn load_referenced_blob_ids(&self) -> Result<HashSet<BlobId>> {
        let _ = self.inner.db.flush().await;
        Ok(self
            .inner
            .db
            .read(|db| db.list_referenced_blob_ids())
            .await?)
    }

    pub async fn prune_orphan_blobs(&self, bg: &BackgroundExecutor) -> Result<BlobPruneResult> {
        let referenced = self.load_referenced_blob_ids().await?;
        let blobs_store = Arc::clone(&self.inner.blobs);
        Ok(bg
            .spawn(async move { blobs_store.prune_unreferenced(&referenced, 0) })
            .await)
    }

    pub fn upsert_workspace(&self, workspace: &WorkspaceConfig) {
        let _ = self.inner.chat_runtime.commit_workspace_upsert(
            workspace.clone(),
            None,
            CommitMode::Detached,
        );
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
        let teardown_targets = chat_ids.iter().map(|id| (id.clone(), false)).collect();
        self.teardown_workspace_runtime(workspace_id, teardown_targets, cx);

        let _ = self.inner.chat_runtime.commit_workspace_delete(
            workspace_id,
            chat_ids,
            CommitMode::Detached,
        );
    }

    pub fn remove_workspace_keep_data(
        &self,
        workspace_id: &WorkspaceId,
        chats: Vec<(ChatId, bool)>,
        removed_at_ms: u64,
        cx: &App,
    ) {
        self.teardown_workspace_runtime(workspace_id, chats, cx);
        let _ = self.inner.chat_runtime.commit_workspace_remove_keep_data(
            workspace_id,
            removed_at_ms,
            CommitMode::Detached,
        );
    }

    pub fn restore_workspace_and_load(
        &self,
        workspace: WorkspaceConfig,
        cx: &App,
    ) -> impl Future<Output = Result<RestoredWorkspaceData>> + 'static + use<> {
        self.call_runtime(cx, move |rt| async move {
            rt.restore_workspace_with(workspace, |rx, workspace_id, cipher| {
                let chats = rx.list_chats(&ChatListFilter {
                    workspace_id: Some(workspace_id.clone()),
                    include_archived: false,
                    chat_type: Some(ChatType::Main),
                    parent_chat_id: None,
                    ..ChatListFilter::default()
                })?;

                Ok(RestoredWorkspaceData {
                    workspace_id: workspace_id.clone(),
                    chats,
                    terminals: rx.list_workspace_terminals(workspace_id)?,
                    drafts: rx.list_workspace_drafts(workspace_id)?,
                    mcp_servers: sort_mcp_servers(
                        &rx.list_workspace_mcp_servers(workspace_id, cipher)?,
                    ),
                    repo_script_trusts: rx.list_workspace_repo_script_trusts(
                        workspace_id,
                        Some(WORKSPACE_PRETRUST_TARGET_KEY),
                    )?,
                })
            })
            .await
        })
    }

    pub fn cleanup_temporary_workspaces_detached(&self) {
        self.db_write_detached(cleanup_temporary_workspaces_in_db);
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

        if !purge.chat_ids.is_empty()
            && let Ok(referenced) = self.load_referenced_blob_ids().await
        {
            let blobs_store = Arc::clone(&self.inner.blobs);
            let _ = Self::run_blocking_in_runtime(move || {
                blobs_store.prune_unreferenced(&referenced, 0)
            })
            .await;
        }

        Ok(purge)
    }

    pub fn update_app_state(
        &self,
        preferences_patch: Option<AppPreferencesUpdate>,
        desktop_ui_patch: Option<DesktopUiStateUpdate>,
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
        self.db_write_detached(move |db| {
            update_persisted_app_state(db, preferences_patch, desktop_ui_patch, now)
        });
    }

    pub fn load_full_transcript(
        &self,
        chat_id: &ChatId,
        cx: &App,
    ) -> impl Future<Output = Result<Vec<TranscriptItem>>> + 'static + use<> {
        let chat_id = chat_id.clone();

        self.call_runtime(cx, move |rt| async move {
            if let Some(items) = rt.full_items_if_complete(&chat_id).await {
                return Ok(items);
            }

            if let Some(active) = rt.get_active_chat(&chat_id) {
                active.checkpoint_to_storage().await;
            }

            let _ = rt.db().flush().await;

            let slice = rt
                .db()
                .read(move |db| {
                    db.get_transcript_slice(&chat_id, &TranscriptSliceFilter::default())
                })
                .await?;

            Ok::<_, StorageError>(slice.items)
        })
    }

    pub fn load_history_page(
        &self,
        chat_id: &ChatId,
        before_seq: usize,
        page_size: usize,
        cx: &App,
    ) -> impl Future<Output = Result<PreparedHistoryPage>> + 'static + use<> {
        let chat_id = chat_id.clone();

        self.call_runtime(cx, move |rt| async move {
            let page = rt
                .load_history_page_before(&chat_id, before_seq as i64, page_size)
                .await?;
            Ok::<_, ChatError>(PreparedHistoryPage::from_page(page))
        })
    }

    pub fn outline(
        &self,
        chat_id: &ChatId,
        cx: &App,
    ) -> impl Future<Output = Result<ConversationOutline>> + 'static + use<> {
        let chat_id = chat_id.clone();
        self.call_runtime(cx, move |rt| async move { rt.outline(&chat_id).await })
    }

    pub fn load_recent_user_prompts(
        &self,
        chat_id: &ChatId,
        limit: usize,
        cx: &App,
    ) -> impl Future<Output = Result<Vec<String>>> + 'static + use<> {
        let chat_id = chat_id.clone();

        self.call_runtime(cx, move |rt| async move {
            if let Some(prompts) = rt.recent_user_prompts_if_active(&chat_id, limit).await {
                return Ok(prompts);
            }
            rt.db()
                .read(move |db| db.get_recent_user_prompts(&chat_id, limit))
                .await
        })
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
        let chat_id = chat_id.clone();

        self.call_runtime(cx, move |rt| async move {
            let page = rt
                .db()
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

            Ok::<_, StorageError>(PreparedHistoryPage::from_page(page))
        })
    }
}

/// Subdirectory under the base user-data directory used when launched with `--testing`.
pub const TESTING_DATA_DIR_NAME: &str = "testing";

/// Resolves the platform user-data directory, respecting `NMD_DATA_DIR` for isolated profiles.
///
/// When `testing` is `true` (`--testing`), resolves to `<data_dir>/testing`.
pub fn resolve_data_dir(testing: bool) -> PathBuf {
    resolve_data_dir_for_mode(dirs::resolve_data_dir("NMD_DATA_DIR", "NiuMaDev"), testing)
}

pub(crate) fn resolve_data_dir_for_mode(base_dir: PathBuf, testing: bool) -> PathBuf {
    if testing {
        base_dir.join(TESTING_DATA_DIR_NAME)
    } else {
        base_dir
    }
}
