//! Single-process bridge connecting the GPUI foreground thread to SQLite storage and
//! the Tokio-hosted `AppRuntime`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use std::{env, fs};

use anyhow::{Context as _, Result, bail};
use gpui::{App, AsyncApp};
use nmt_protocol::id::{ChatId, ExternalChatId, WorkspaceId};
use nmt_protocol::provider::ProviderConfig;
use nmt_protocol::state::{
    AppPreferencesPatch, DesktopUiStatePatch, PatchedAppState, PersistedAppState,
};
use nmt_protocol::workspace::{ChatKind, ChatLifecycle, WorkspaceConfig};
use nmt_runtime::app_runtime::{AppRuntime, AppRuntimeConfig, default_builtin_providers};
use nmt_runtime::workspace::{GitBranchReader, WorkspaceFileIndex};
use nmt_storage::blob_store::BlobStore;
use nmt_storage::database::SqliteDatabase;
use nmt_storage::html_render_store::HtmlRenderStore;
use nmt_storage::records::{
    ChatDeleteOptions, ChatListFilter, ChatRecord, ChatRecordPatch, TranscriptPage,
};
use parking_lot::Mutex;
use serde_json::Map;
use uuid::Uuid;

pub const DEFAULT_HISTORY_TAIL_SIZE: usize = 100;

/// Initial persisted desktop state hydrated synchronously on startup before the first frame.
#[derive(Clone, Debug)]
pub struct HydratedShellState {
    pub workspaces: Vec<WorkspaceConfig>,
    pub providers: Vec<ProviderConfig>,
    pub chats: Vec<ChatRecord>,
    pub persisted_app_state: PersistedAppState,
}

struct RuntimeBridgeInner {
    data_dir: Option<PathBuf>,
    db: Arc<Mutex<SqliteDatabase>>,
    blobs: Arc<BlobStore>,
    html_renders: Arc<HtmlRenderStore>,
    file_index: WorkspaceFileIndex,
    git_branch: GitBranchReader,
    runtime: Mutex<Option<Arc<AppRuntime>>>,
    runtime_error: Mutex<Option<String>>,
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

        let db_path = data_dir.join("niumaterm.sqlite");

        let db = SqliteDatabase::open(&db_path)
            .with_context(|| format!("failed to open SQLite database {}", db_path.display()))?;

        let blobs = BlobStore::open(data_dir.join("blobs"))
            .context("failed to open blob store directory")?;

        let html_renders = HtmlRenderStore::open(data_dir.join("html-renders"))
            .context("failed to open html render store directory")?;

        Self::from_parts(Some(data_dir), db, blobs, html_renders)
    }

    /// Opens an in-memory SQLite database backed by `scratch_dir` for fast isolated tests.
    pub fn open_in_memory(scratch_dir: &Path) -> Result<Self> {
        fs::create_dir_all(scratch_dir)?;

        let db = SqliteDatabase::open_in_memory().context("failed to open in-memory SQLite")?;
        let blobs = BlobStore::open(scratch_dir.join("blobs"))?;
        let html_renders = HtmlRenderStore::open(scratch_dir.join("html-renders"))?;

        Self::from_parts(None, db, blobs, html_renders)
    }

    fn from_parts(
        data_dir: Option<PathBuf>,
        db: SqliteDatabase,
        blobs: BlobStore,
        html_renders: HtmlRenderStore,
    ) -> Result<Self> {
        seed_default_providers_if_empty(&db)?;

        Ok(Self {
            inner: Arc::new(RuntimeBridgeInner {
                data_dir,
                db: Arc::new(Mutex::new(db)),
                blobs: Arc::new(blobs),
                html_renders: Arc::new(html_renders),
                file_index: WorkspaceFileIndex::default(),
                git_branch: GitBranchReader::new(),
                runtime: Mutex::new(None),
                runtime_error: Mutex::new(None),
            }),
        })
    }

    pub fn data_dir(&self) -> Option<&Path> {
        self.inner.data_dir.as_deref()
    }

    pub fn runtime(&self) -> Option<Arc<AppRuntime>> {
        self.inner.runtime.lock().clone()
    }

    pub fn runtime_error(&self) -> Option<String> {
        self.inner.runtime_error.lock().clone()
    }

    pub fn file_index(&self) -> &WorkspaceFileIndex {
        &self.inner.file_index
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

        let config = AppRuntimeConfig::new(
            Arc::clone(&self.inner.db),
            Arc::clone(&self.inner.blobs),
            Arc::clone(&self.inner.html_renders),
        );

        let tokio_task =
            gpui_tokio::Tokio::spawn(cx, async move { AppRuntime::start(config).await });

        cx.spawn(async move |cx| {
            let outcome = match tokio_task.await {
                Ok(Ok(runtime)) => {
                    *bridge.inner.runtime.lock() = Some(runtime);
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
        let db = self.inner.db.lock();
        let workspaces = db.list_workspaces()?;
        let providers = db.list_providers()?;

        let chats = db.list_chats(&ChatListFilter {
            workspace_id: None,
            include_archived: false,
            chat_kind: Some(ChatKind::Main),
            parent_chat_id: None,
        })?;

        let persisted_app_state = db.get_persisted_app_state()?;

        Ok(HydratedShellState {
            workspaces,
            providers,
            chats,
            persisted_app_state,
        })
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

    pub fn create_local_chat(
        &self,
        workspace_id: &WorkspaceId,
        provider: &ProviderConfig,
        cwd: String,
        title: Option<String>,
    ) -> Result<ChatRecord> {
        if let Some(runtime) = self.runtime() {
            return Ok(runtime.create_local_chat(workspace_id, provider, cwd, title)?);
        }

        let now = now_ms();
        let chat_id = ChatId::from(Uuid::new_v4().to_string());

        let resolved_title = title
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("New Chat")
            .to_string();

        let record = ChatRecord {
            chat_id: chat_id.clone(),
            workspace_id: workspace_id.clone(),
            provider_id: provider.id.clone(),
            provider_kind: provider.kind(),
            backend_id: provider.id.as_str().to_string(),
            external_chat_id: ExternalChatId::from(format!("local-{}", chat_id.as_str())),
            cwd,
            title: resolved_title,
            lifecycle: ChatLifecycle::Open,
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
            backend_meta: Map::new(),
            created_at_ms: now,
            updated_at_ms: now,
            archived_at_ms: None,
        };

        self.inner.db.lock().upsert_chat(&record)?;

        Ok(record)
    }

    pub fn fork_local_chat(
        &self,
        source_chat_id: &ChatId,
        title: Option<String>,
    ) -> Result<ChatRecord> {
        if let Some(runtime) = self.runtime() {
            return Ok(runtime.fork_local_chat(source_chat_id, title)?);
        }

        let db = self.inner.db.lock();

        let source = db
            .get_chat(source_chat_id)?
            .context("source chat not found")?;

        let now = now_ms();
        let chat_id = ChatId::from(Uuid::new_v4().to_string());

        let resolved_title = title
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("{} (Fork)", source.title));

        let record = ChatRecord {
            chat_id: chat_id.clone(),
            workspace_id: source.workspace_id,
            provider_id: source.provider_id,
            provider_kind: source.provider_kind,
            backend_id: source.backend_id,
            external_chat_id: ExternalChatId::from(format!("local-{}", chat_id.as_str())),
            cwd: source.cwd,
            title: resolved_title,
            lifecycle: ChatLifecycle::Open,
            chat_kind: source.chat_kind,
            parent_chat_id: Some(source_chat_id.clone()),
            forked_from_turn: None,
            forked_from_item_id: None,
            pending_handoff_text: None,
            tab_order: now as i64,
            last_mode_id: source.last_mode_id,
            last_model_id: source.last_model_id,
            last_thought_level: source.last_thought_level,
            usage: source.usage,
            plan: source.plan,
            backend_meta: source.backend_meta,
            created_at_ms: now,
            updated_at_ms: now,
            archived_at_ms: None,
        };

        db.fork_chat_record(&record, source_chat_id, i64::MAX)?;

        Ok(record)
    }

    pub fn update_chat_title(&self, chat_id: &ChatId, title: String) -> Result<Option<ChatRecord>> {
        let trimmed = title.trim().to_string();

        if trimmed.is_empty() {
            bail!("chat title must not be empty");
        }

        let patch = ChatRecordPatch {
            title: Some(trimmed),
            updated_at_ms: Some(now_ms()),
            ..ChatRecordPatch::default()
        };

        Ok(self.inner.db.lock().update_chat(chat_id, &patch)?)
    }

    pub fn delete_chat_record(&self, chat_id: &ChatId, cx: &mut App) -> Result<bool> {
        if let Some(runtime) = self.runtime() {
            let target = chat_id.clone();

            gpui_tokio::Tokio::spawn(cx, async move {
                let _ = runtime.delete_chat(&target).await;
            })
            .detach();
        }

        Ok(self
            .inner
            .db
            .lock()
            .delete_chat(chat_id, &ChatDeleteOptions::default())?)
    }

    pub fn hibernate_chat(&self, chat_id: &ChatId, cx: &mut App) {
        if let Some(runtime) = self.runtime() {
            let target = chat_id.clone();

            gpui_tokio::Tokio::spawn(cx, async move {
                runtime.hibernate_chat(&target).await;
            })
            .detach();
        }
    }

    pub fn patch_app_state(
        &self,
        preferences_patch: Option<AppPreferencesPatch>,
        desktop_ui_patch: Option<DesktopUiStatePatch>,
    ) -> Result<PatchedAppState> {
        Ok(self.inner.db.lock().patch_persisted_app_state(
            preferences_patch,
            desktop_ui_patch,
            now_ms(),
        )?)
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
        before_index: usize,
        page_size: usize,
    ) -> Result<TranscriptPage> {
        Ok(self
            .inner
            .db
            .lock()
            .get_transcript_page(chat_id, before_index, page_size)?)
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
            .join("NiumaTerm");
    }

    #[cfg(target_os = "windows")]
    if let Some(app_data) = env::var_os("APPDATA") {
        return PathBuf::from(app_data).join("NiumaTerm");
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = env::var_os("XDG_DATA_HOME")
            && !xdg.is_empty()
        {
            return PathBuf::from(xdg).join("NiumaTerm");
        }

        if let Some(home) = env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("NiumaTerm");
        }
    }

    env::temp_dir().join("NiumaTerm")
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
