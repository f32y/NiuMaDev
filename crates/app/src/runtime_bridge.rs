//! Single-process bridge connecting the GPUI foreground thread to SQLite storage and
//! the Tokio-hosted `AppRuntime`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use std::{env, fs};

use anyhow::{Context as _, Result, anyhow, bail};
use gpui::{App, AsyncApp};
use nmt_protocol::chat::{
    BlobRef, ChatPatch, ChatPhase, ChatSnapshot, ConversationOutline, FileReference, ViewCursor,
    ViewSlots,
};
use nmt_protocol::id::{ChatId, ExternalChatId, WorkspaceId};
use nmt_protocol::provider::{ProviderConfig, ProviderKind};
use nmt_protocol::state::{
    AppPreferencesPatch, DesktopUiStatePatch, PatchedAppState, PersistedAppState,
};
use nmt_protocol::trust::{
    RepoScriptApprovalMode, RepoScriptFileDigest, WorkspaceTrustApproveResult,
    WorkspaceTrustPrepareResult,
};
use nmt_protocol::workspace::{ChatKind, ChatLifecycle, WorkspaceConfig, WorkspaceGitBranch};
use nmt_runtime::agent_client::{PermissionDecision, QuestionDecision, UrlDecision};
use nmt_runtime::app_runtime::{
    AgentClientFactory, AppRuntime, AppRuntimeConfig, ResumeChatRequest, default_builtin_providers,
};
use nmt_runtime::workspace::{
    GitBranchReader, WORKSPACE_PRETRUST_TARGET_KEY, WorkspaceFileIndex, WorkspaceFileSearchResult,
    WorkspaceTrustEnvOptions, approve_workspace_scripts_and_pre_trust, prepare_workspace_pre_trust,
    read_git_branch_for_dir,
};
use nmt_storage::blob_store::BlobStore;
use nmt_storage::database::SqliteDatabase;
use nmt_storage::html_render_store::HtmlRenderStore;
use nmt_storage::records::{
    ChatDeleteOptions, ChatListFilter, ChatRecord, ChatRecordPatch, TranscriptPage,
};
use parking_lot::Mutex;
use serde_json::Map;
use tokio::sync::broadcast;
use uuid::Uuid;

pub const DEFAULT_HISTORY_TAIL_SIZE: usize = 100;
pub const HISTORY_PAGE_SIZE: usize = 200;

/// Result of attaching a conversation view to either a live `AppRuntime` broadcast stream or an
/// immediate SQLite snapshot before runtime startup finishes.
pub enum AttachedChat {
    Live {
        snapshot: ChatSnapshot,
        patches_rx: broadcast::Receiver<ChatPatch>,
    },
    OfflineSnapshot(ChatSnapshot),
}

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
    trust_agent_home: Option<PathBuf>,
    db: Arc<Mutex<SqliteDatabase>>,
    blobs: Arc<BlobStore>,
    html_renders: Arc<HtmlRenderStore>,
    file_index: Arc<WorkspaceFileIndex>,
    git_branch: GitBranchReader,
    client_factory: Option<Arc<dyn AgentClientFactory>>,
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

        Self::from_parts(Some(data_dir), None, db, blobs, html_renders, None)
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
        let trust_agent_home = Some(scratch_dir.join("agent-home"));

        Self::from_parts(
            None,
            trust_agent_home,
            db,
            blobs,
            html_renders,
            client_factory,
        )
    }

    fn from_parts(
        data_dir: Option<PathBuf>,
        trust_agent_home: Option<PathBuf>,
        db: SqliteDatabase,
        blobs: BlobStore,
        html_renders: HtmlRenderStore,
        client_factory: Option<Arc<dyn AgentClientFactory>>,
    ) -> Result<Self> {
        seed_default_providers_if_empty(&db)?;

        Ok(Self {
            inner: Arc::new(RuntimeBridgeInner {
                data_dir,
                trust_agent_home,
                db: Arc::new(Mutex::new(db)),
                blobs: Arc::new(blobs),
                html_renders: Arc::new(html_renders),
                file_index: Arc::new(WorkspaceFileIndex::default()),
                git_branch: GitBranchReader::new(),
                client_factory,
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

    pub fn blob_store(&self) -> &Arc<BlobStore> {
        &self.inner.blobs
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

        config.client_factory = self.inner.client_factory.clone();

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
            if let Some(active) = runtime.get_active_chat(source_chat_id) {
                active.checkpoint_to_storage();
            }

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

    pub fn update_chat_provider(
        &self,
        chat_id: &ChatId,
        provider: &ProviderConfig,
    ) -> Result<Option<ChatRecord>> {
        let db = self.inner.db.lock();

        let Some(mut record) = db.get_chat(chat_id)? else {
            return Ok(None);
        };

        record.provider_id = provider.id.clone();
        record.provider_kind = provider.kind();
        record.backend_id = provider.id.as_str().to_string();
        record.updated_at_ms = now_ms();

        db.upsert_chat(&record)?;

        Ok(Some(record))
    }

    pub fn delete_chat_record(&self, chat_id: &ChatId, cx: &mut App) -> Result<bool> {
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

    pub fn hibernate_chat(&self, chat_id: &ChatId, cx: &mut App) {
        if let Some(runtime) = self.runtime() {
            let target = chat_id.clone();

            gpui_tokio::Tokio::handle(cx).spawn(async move {
                runtime.hibernate_chat(&target).await;
            });
        }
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
        let page = db.get_transcript_tail(chat_id, page_size)?;
        let end_index = page.start_index + page.items.len();

        let snapshot = ChatSnapshot {
            chat_id: record.chat_id,
            cursor: ViewCursor {
                revision: 0,
                start_index: page.start_index,
                end_index,
                total_items: page.total_items,
            },
            items: page.items,
            slots: ViewSlots {
                phase: ChatPhase::Idle,
                title: record.title,
                plan: record.plan,
                usage: record.usage,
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
        on_result: impl FnOnce(Result<(), String>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.runtime();

        let tokio_task = gpui_tokio::Tokio::spawn(cx, async move {
            let Some(runtime) = runtime else {
                return Err("Runtime is still starting".to_string());
            };

            let active = match runtime.get_active_chat(&chat_id) {
                Some(existing) if existing.is_live() => existing,
                _ => {
                    let mcp_servers = runtime
                        .effective_mcp_servers(&workspace_id)
                        .unwrap_or_default();

                    runtime
                        .resume_chat(ResumeChatRequest {
                            chat_id: chat_id.clone(),
                            provider,
                            mcp_servers,
                            allow_html_file_read: false,
                        })
                        .await
                        .map_err(|err| err.to_string())?
                }
            };

            if steer
                && matches!(
                    active.phase(),
                    ChatPhase::Prompting | ChatPhase::AwaitingPermission
                )
            {
                let _ = active.cancel_turn().await;
            }

            active
                .submit_prompt(text, attachments, references)
                .map_err(|err| err.to_string())
        });

        cx.spawn(async move |cx| {
            let outcome = match tokio_task.await {
                Ok(result) => result,
                Err(err) => Err(format!("Prompt task failed: {err}")),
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

    pub fn set_mode(
        &self,
        chat_id: ChatId,
        mode_id: String,
        cx: &mut App,
        on_result: impl FnOnce(Result<(), String>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.runtime();

        let tokio_task = gpui_tokio::Tokio::spawn(cx, async move {
            let Some(runtime) = runtime else {
                return Err("Runtime is still starting".to_string());
            };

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

        let tokio_task = gpui_tokio::Tokio::spawn(cx, async move {
            let Some(runtime) = runtime else {
                return Err("Runtime is still starting".to_string());
            };

            runtime
                .set_config_option(&chat_id, config_id, value)
                .await
                .map_err(|err| err.to_string())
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

    pub fn remove_queued_prompt(&self, chat_id: &ChatId, item_id: &str) -> bool {
        self.runtime()
            .and_then(|runtime| runtime.get_active_chat(chat_id))
            .is_some_and(|active| active.remove_queued_prompt(item_id))
    }

    pub fn resume_queue(&self, chat_id: &ChatId) -> Result<()> {
        let Some(active) = self
            .runtime()
            .and_then(|runtime| runtime.get_active_chat(chat_id))
        else {
            return Ok(());
        };

        active.resume_queue()?;

        Ok(())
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

    pub fn prepare_workspace_trust(
        &self,
        workspace: &WorkspaceConfig,
        provider_kind: ProviderKind,
        global_auto_pre_trust: bool,
    ) -> WorkspaceTrustPrepareResult {
        let stored_trust = self
            .inner
            .db
            .lock()
            .get_repo_script_trust(&workspace.id, WORKSPACE_PRETRUST_TARGET_KEY)
            .ok()
            .flatten();

        let env_opts = self.trust_env_options();

        prepare_workspace_pre_trust(
            workspace,
            provider_kind,
            global_auto_pre_trust,
            stored_trust.as_ref(),
            &env_opts,
        )
    }

    pub fn approve_workspace_trust(
        &self,
        workspace: &WorkspaceConfig,
        provider_kind: ProviderKind,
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

        let env_opts = self.trust_env_options();
        let db = Arc::clone(&self.inner.db);

        approve_workspace_scripts_and_pre_trust(
            workspace,
            Some(provider_kind),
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

    fn trust_env_options(&self) -> WorkspaceTrustEnvOptions {
        if let Some(agent_home) = &self.inner.trust_agent_home {
            let mut env_map = BTreeMap::new();

            env_map.insert("HOME".to_string(), agent_home.to_string_lossy().to_string());

            WorkspaceTrustEnvOptions {
                agent_home: Some(agent_home.clone()),
                env: env_map,
            }
        } else {
            WorkspaceTrustEnvOptions {
                agent_home: None,
                env: env::vars().collect(),
            }
        }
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

    /// Loads all history pages from `before_index` back through `target_seq` in one batched result.
    pub fn load_history_through_seq(
        &self,
        chat_id: &ChatId,
        before_index: usize,
        target_seq: usize,
    ) -> Result<TranscriptPage> {
        let db = self.inner.db.lock();

        let mut pages: Vec<TranscriptPage> = Vec::new();
        let mut cursor = before_index;
        let mut total_items = before_index;

        while cursor > target_seq {
            let page = db.get_transcript_page(chat_id, cursor, HISTORY_PAGE_SIZE)?;

            total_items = total_items.max(page.total_items);

            if page.items.is_empty() || page.start_index >= cursor {
                break;
            }

            cursor = page.start_index;

            pages.push(page);
        }

        if pages.is_empty() {
            return Ok(TranscriptPage {
                start_index: before_index,
                end_index: before_index,
                total_items,
                items: Vec::new(),
            });
        }

        let total_len: usize = pages.iter().map(|page| page.items.len()).sum();

        let start_index = pages
            .last()
            .map_or(before_index, |oldest| oldest.start_index);

        let mut combined = Vec::with_capacity(total_len);

        for mut page in pages.into_iter().rev() {
            combined.append(&mut page.items);
        }

        let end_index = start_index + combined.len();

        Ok(TranscriptPage {
            start_index,
            end_index,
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
