//! Chat lifecycle, live session attachment, prompt submission, queue control, and interaction dispatch.

use std::future::Future;
use std::path::Path;
use std::result;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use gpui::{App, AsyncApp};
use gpui_tokio::Tokio;
use nmd_base::FieldPatch;
use nmd_base::error::DomainErrorCode;
use nmd_base::id::{BackgroundTaskId, ChatId, ExternalChatId, ProviderId, SubagentId, WorkspaceId};
use nmd_chat::agent_client::normalize_chat_title;
use nmd_chat::error::ChatError;
use nmd_chat::host_events::HostEvent;
use nmd_chat::load_background_task_output_blocking;
use nmd_chat::provider_ops::{PendingChatOptions, sanitize_endpoint_for_log};
use nmd_chat::runtime::{ChatRuntime, RewindChatRequest, rename_chat_in_db};
use nmd_chat::thought_level_memory::ModelThoughtLevelMemory;
use nmd_chat_ui::{PreparsedTranscriptMarkdown, preparse_transcript_markdown};
#[cfg(test)]
use nmd_protocol::chat::TranscriptItem;
use nmd_protocol::chat::{
    ArtifactStatus, BackgroundTask, BackgroundTaskOutputSnapshot, BlobRef, ChatBackendMeta,
    ChatConfigOption, ChatPhase, ChatSnapshot, FileReference, PermissionDecision, QuestionDecision,
    RewindChatOutcome, RewindScope, StoredComposerDraft, SubagentStopOutcome, UrlDecision,
    is_thought_level_option_id,
};
use nmd_protocol::provider::DiscoveredProviderModel;
use nmd_protocol::workspace::{ChatKind, ChatLifecycle};
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::{ChatDeleteOptions, ChatListFilter, ChatRecord, ChatRecordPatch};
use nmd_storage::{CoalesceKey, DbRead, StorageError};
use parking_lot::Mutex;
use tokio::sync::Mutex as AsyncMutex;
use tracing::{debug, warn};
use uuid::Uuid;

use super::session_startup::{
    PreStartChatOptions, find_config_option_value, flush_pending_options_after_start,
    start_or_reconnect_chat,
};
use super::{
    AppRuntime, AttachedChat, OpenedSubagent, PromptActionError, RecoveredChatStream, now_ms,
    spawn_tokio_opt, spawn_tokio_result,
};

impl AppRuntime {
    pub fn create_local_chat(
        &self,
        workspace_id: &WorkspaceId,
        provider: &ProviderConfig,
        cwd: String,
        title: Option<String>,
    ) -> ChatRecord {
        let custom_models: Vec<&str> = provider
            .models
            .as_ref()
            .map(|m| m.custom_models.iter().map(|c| c.slug.as_str()).collect())
            .unwrap_or_default();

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
            pinned: false,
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
            last_activity_at_ms: None,
            archived_at_ms: None,
        };

        self.inner
            .chat_runtime
            .register_new_local_chat(record.clone(), provider);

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
                .is_some_and(|api| api.is_redacted()),
            "created unpersisted local chat"
        );

        record
    }

    /// Materializes a lazily created local chat record into SQLite and notifies remote observers.
    pub fn persist_local_chat(&self, record: ChatRecord) {
        let chat_id = record.chat_id.clone();

        self.inner
            .db
            .write_detached(move |db| db.upsert_chat(&record));

        self.inner
            .chat_runtime
            .host_events()
            .emit(HostEvent::ChatSummaryChanged { chat_id });
    }

    pub fn register_dormant_local_chat(&self, record: ChatRecord, provider: &ProviderConfig) {
        self.inner
            .chat_runtime
            .register_new_local_chat(record, provider);
    }

    pub fn discard_unpersisted_chat(&self, chat_id: &ChatId, cx: &mut App) {
        self.clear_pending_chat_options(chat_id);
        self.inner.chat_start_locks.lock().remove(chat_id);

        if let Some(runtime) = self.chat_runtime() {
            let target = chat_id.clone();

            gpui_tokio::Tokio::handle(cx).spawn(async move {
                runtime.close_chat_without_db(&target, false).await;
            });
        }
    }

    pub fn update_unpersisted_chat_provider(&self, chat_id: &ChatId, provider: &ProviderConfig) {
        self.clear_pending_chat_options(chat_id);

        self.inner.chat_runtime.update_dormant_chat_provider(
            chat_id,
            provider.id.clone(),
            provider.kind(),
        );
    }

    pub fn apply_live_chat_custom_title(
        &self,
        chat_id: &ChatId,
        custom_title: Option<&str>,
    ) -> (Option<String>, u64) {
        let now = now_ms();

        let live_effective_title = self
            .inner
            .chat_runtime
            .get_active_chat(chat_id)
            .map(|active| active.apply_custom_title(custom_title));

        (live_effective_title, now)
    }

    pub fn fork_local_chat(
        &self,
        source_chat_id: &ChatId,
        title: Option<String>,
        up_to_turn: Option<u32>,
        cx: &App,
    ) -> impl Future<Output = Result<ChatRecord>> + 'static + use<> {
        let db = self.inner.db.clone();
        let runtime = Arc::clone(&self.inner.chat_runtime);
        let source_chat_id = source_chat_id.clone();

        let task = Tokio::spawn(cx, async move {
            let _ = db.flush().await;

            Ok(runtime
                .fork_local_chat(&source_chat_id, title, up_to_turn)
                .await?)
        });

        async move { task.await.context("fork local chat task failed")? }
    }

    pub fn create_side_chat(
        &self,
        parent_chat_id: &ChatId,
        title: Option<String>,
        cx: &App,
    ) -> impl Future<Output = Result<ChatRecord>> + 'static + use<> {
        let db = self.inner.db.clone();
        let runtime = Arc::clone(&self.inner.chat_runtime);
        let parent_chat_id = parent_chat_id.clone();

        let task = Tokio::spawn(cx, async move {
            let _ = db.flush().await;

            Ok(runtime.create_side_chat(&parent_chat_id, title).await?)
        });

        async move { task.await.context("create side chat task failed")? }
    }

    pub async fn list_side_chats_for_parent(
        &self,
        parent_chat_id: &ChatId,
    ) -> Result<Vec<ChatRecord>> {
        let _ = self.inner.db.flush().await;

        let parent_chat_id = parent_chat_id.clone();

        Ok(self
            .inner
            .db
            .read(move |db| {
                db.list_chats(&ChatListFilter {
                    workspace_id: None,
                    include_archived: false,
                    chat_kind: Some(ChatKind::Side),
                    parent_chat_id: Some(parent_chat_id),
                })
            })
            .await?)
    }

    pub fn promote_side_chat(
        &self,
        side_chat_id: &ChatId,
        cx: &App,
    ) -> impl Future<Output = Result<Option<ChatRecord>>> + 'static + use<> {
        let db = self.inner.db.clone();
        let runtime = Arc::clone(&self.inner.chat_runtime);
        let side_chat_id = side_chat_id.clone();

        let task = Tokio::spawn(cx, async move {
            let _ = db.flush().await;

            Ok(runtime.promote_side_chat(&side_chat_id).await?)
        });

        async move { task.await.context("promote side chat task failed")? }
    }

    pub fn rename_chat(
        &self,
        chat_id: &ChatId,
        custom_title: Option<&str>,
    ) -> (Option<String>, u64) {
        let (live_effective_title, now) = self.apply_live_chat_custom_title(chat_id, custom_title);

        let chat_id_write = chat_id.clone();
        let custom_for_write = custom_title.map(str::to_owned);

        self.inner.db.write_detached(move |db| {
            let _ = rename_chat_in_db(db, &chat_id_write, custom_for_write.as_deref())?;

            Ok(())
        });

        self.inner
            .chat_runtime
            .host_events()
            .emit(HostEvent::ChatSummaryChanged {
                chat_id: chat_id.clone(),
            });

        (live_effective_title, now)
    }

    pub fn update_chat_provider(&self, chat_id: &ChatId, provider: &ProviderConfig) {
        self.clear_pending_chat_options(chat_id);

        let chat_id_write = chat_id.clone();
        let provider_id = provider.id.clone();
        let provider_kind = provider.kind();
        let now = now_ms();

        self.inner.db.write_detached(move |db| {
            let Some(mut record) = db.read().get_chat(&chat_id_write)? else {
                return Ok(());
            };

            record.provider_id = Some(provider_id);
            record.provider_kind = provider_kind;
            record.last_mode_id = None;
            record.last_model_id = None;
            record.last_thought_level = None;
            record.updated_at_ms = now;

            db.upsert_chat(&record)
        });

        self.inner.chat_runtime.update_dormant_chat_provider(
            chat_id,
            provider.id.clone(),
            provider.kind(),
        );
    }

    /// Persists or deletes a chat's composer draft through the coalesced SQLite write queue.
    ///
    /// Both saves and clears share `CoalesceKey::ChatDraft(chat_id)` so a later clear supersedes
    /// any queued unstarted save instead of racing with the ordered write queue.
    pub fn save_draft(&self, chat_id: &ChatId, draft: StoredComposerDraft) {
        let key = CoalesceKey::ChatDraft(chat_id.clone());
        let chat_id = chat_id.clone();
        let now = now_ms();

        self.inner.db.write_coalesced(key, move |db| {
            if draft.is_empty() {
                return db.delete_draft(&chat_id);
            }

            if db.read().get_chat(&chat_id)?.is_none() {
                return Ok(());
            }

            db.set_draft(&chat_id, &draft, now)
        });
    }

    pub fn delete_draft(&self, chat_id: &ChatId) {
        self.save_draft(chat_id, StoredComposerDraft::default());
    }

    /// Supersedes any queued coalesced draft write for a chat that is being deleted from SQLite.
    pub fn cancel_pending_draft_write(&self, chat_id: &ChatId) {
        self.inner
            .db
            .write_coalesced(CoalesceKey::ChatDraft(chat_id.clone()), |_| Ok(()));
    }

    pub fn delete_chat_record(&self, chat_id: &ChatId, cx: &mut App) {
        self.clear_pending_chat_options(chat_id);
        self.cancel_pending_draft_write(chat_id);
        self.inner.chat_start_locks.lock().remove(chat_id);

        if let Some(runtime) = self.chat_runtime() {
            let target = chat_id.clone();

            gpui_tokio::Tokio::handle(cx).spawn(async move {
                runtime.close_chat_without_db(&target, false).await;
            });
        }

        let chat_id_write = chat_id.clone();

        self.inner.db.write_detached(move |db| {
            let _ = db.delete_chat(&chat_id_write, &ChatDeleteOptions::default())?;

            Ok(())
        });

        self.inner
            .chat_runtime
            .host_events()
            .emit(HostEvent::ChatDeleted {
                chat_id: chat_id.clone(),
            });
    }

    /// Resets an open conversation in place: persists non-empty history as `Closed` (or deletes
    /// empty persisted records), tears down any live agent process, and registers a fresh
    /// unpersisted chat inheriting mode, model, and thought-level selections.
    #[allow(clippy::too_many_arguments)]
    pub fn reset_local_chat(
        &self,
        chat_id: &ChatId,
        workspace_id: WorkspaceId,
        cwd: String,
        saved_mode: Option<String>,
        saved_model: Option<String>,
        saved_thought_level: Option<String>,
        old_unpersisted_tab_order: Option<i64>,
        provider: &ProviderConfig,
        cx: &App,
    ) -> ChatRecord {
        let old_pending = self.inner.pending_options.lock().remove(chat_id);

        self.delete_draft(chat_id);
        self.inner.chat_start_locks.lock().remove(chat_id);

        let active_chat = self
            .chat_runtime()
            .and_then(|rt| rt.get_active_chat(chat_id));

        let (live_has_items, live_options) = if let Some(active) = active_chat.as_ref() {
            (active.transcript_item_count() > 0, active.config_options())
        } else {
            (false, Vec::new())
        };

        let inherited_mode = old_pending
            .as_ref()
            .and_then(|pending| pending.mode.clone())
            .or_else(|| find_config_option_value(&live_options, "mode"))
            .or(saved_mode);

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
            .or(saved_model);

        let inherited_thought = old_pending
            .as_ref()
            .and_then(|pending| {
                pending
                    .config_options
                    .iter()
                    .find(|(id, _)| {
                        is_thought_level_option_id(id) || id.eq_ignore_ascii_case("thoughtlevel")
                    })
                    .map(|(_, val)| val.clone())
            })
            .or_else(|| {
                live_options
                    .iter()
                    .find(|opt| opt.is_thought_level())
                    .map(|opt| opt.current_value.trim().to_string())
                    .filter(|val| !val.is_empty())
            })
            .or(saved_thought_level);

        let now = now_ms();
        let new_chat_id = ChatId::from(Uuid::new_v4().to_string());

        let record = ChatRecord {
            chat_id: new_chat_id.clone(),
            workspace_id,
            provider_id: Some(provider.id.clone()),
            provider_kind: provider.kind(),
            external_chat_id: ExternalChatId::from(format!("local-{}", new_chat_id.as_str())),
            cwd,
            title: String::new(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            pinned: false,
            chat_kind: ChatKind::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            pending_handoff_text: None,
            tab_order: old_unpersisted_tab_order.unwrap_or(now as i64),
            last_mode_id: inherited_mode.clone(),
            last_model_id: inherited_model.clone(),
            last_thought_level: inherited_thought.clone(),
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta::default(),
            created_at_ms: now,
            updated_at_ms: now,
            last_activity_at_ms: None,
            archived_at_ms: None,
        };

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
                    && !is_thought_level_option_id(&id)
                    && !id.eq_ignore_ascii_case("thoughtlevel")
                {
                    next_pending.set_config_option(id, value);
                }
            }
        }

        if !next_pending.is_empty() {
            self.inner
                .pending_options
                .lock()
                .insert(record.chat_id.clone(), next_pending);
        }

        if old_unpersisted_tab_order.is_none() {
            let old_chat_id = chat_id.clone();
            let host_events = self.inner.chat_runtime.host_events().clone();

            self.inner.db.write_detached(move |db| {
                let event = db.transaction(|tx| {
                    if tx.read().get_chat(&old_chat_id)?.is_some() {
                        let db_has_items = tx
                            .read()
                            .get_transcript_tail(&old_chat_id, 1)
                            .map(|tail| tail.total_items > 0)
                            .unwrap_or(false);

                        if live_has_items || db_has_items {
                            let _ = tx.close_chat_tab(&old_chat_id, now)?;

                            return Ok(Some(HostEvent::ChatSummaryChanged {
                                chat_id: old_chat_id.clone(),
                            }));
                        } else {
                            let _ = tx.delete_chat(&old_chat_id, &ChatDeleteOptions::default())?;

                            return Ok(Some(HostEvent::ChatDeleted {
                                chat_id: old_chat_id.clone(),
                            }));
                        }
                    }

                    Ok(None)
                })?;

                if let Some(event) = event {
                    host_events.emit(event);
                }

                Ok(())
            });
        }

        self.inner
            .chat_runtime
            .register_new_local_chat(record.clone(), provider);

        if let Some(runtime) = self.chat_runtime() {
            let target = chat_id.clone();

            gpui_tokio::Tokio::handle(cx).spawn(async move {
                runtime.close_chat_without_db(&target, live_has_items).await;
            });
        }

        record
    }

    pub async fn list_workspace_chat_history(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Vec<ChatRecord>> {
        let _ = self.inner.db.flush().await;

        let workspace_id = workspace_id.clone();

        Ok(self
            .inner
            .db
            .read(move |db| {
                db.list_chats(&ChatListFilter {
                    workspace_id: Some(workspace_id),
                    include_archived: true,
                    chat_kind: Some(ChatKind::Main),
                    parent_chat_id: None,
                })
            })
            .await?)
    }

    #[cfg(test)]
    pub async fn seed_transcript_for_test(
        &self,
        chat_id: &ChatId,
        items: Vec<TranscriptItem>,
    ) -> Result<()> {
        let chat_id = chat_id.clone();

        self.inner
            .db
            .write(move |db| db.replace_transcript(&chat_id, &items))
            .await?;

        Ok(())
    }

    pub fn close_chat_tab(&self, chat_id: &ChatId, cx: &mut App) {
        self.clear_pending_chat_options(chat_id);
        self.delete_draft(chat_id);

        if let Some(runtime) = self.chat_runtime() {
            let target = chat_id.clone();

            gpui_tokio::Tokio::handle(cx).spawn(async move {
                runtime.close_chat(&target).await;
            });
        }

        let chat_id_write = chat_id.clone();
        let now = now_ms();

        self.inner.db.write_detached(move |db| {
            let _ = db.close_chat_tab(&chat_id_write, now)?;

            Ok(())
        });
    }

    pub fn set_chat_pinned(&self, chat_id: &ChatId, pinned: bool, updated_at_ms: u64) {
        let chat_id_write = chat_id.clone();

        self.inner.db.write_detached(move |db| {
            let _ = db.set_chat_pinned(&chat_id_write, pinned, updated_at_ms)?;

            Ok(())
        });
    }

    pub fn archive_chat(&self, chat_id: &ChatId, cx: &mut App) {
        self.clear_pending_chat_options(chat_id);
        self.delete_draft(chat_id);

        if let Some(runtime) = self.chat_runtime() {
            let target = chat_id.clone();

            gpui_tokio::Tokio::handle(cx).spawn(async move {
                runtime.archive_chat(&target).await;
            });
        }

        let chat_id_write = chat_id.clone();
        let now = now_ms();

        self.inner.db.write_detached(move |db| {
            let _ = db.archive_chat(&chat_id_write, now)?;

            Ok(())
        });
    }

    pub fn chat_has_live_items(&self, chat_id: &ChatId) -> bool {
        self.chat_runtime()
            .and_then(|rt| rt.get_active_chat(chat_id))
            .is_some_and(|active| active.transcript_item_count() > 0)
    }

    /// Returns `true` when `chat_id` has no persisted transcript items and no persisted side
    /// chats in SQLite, making it safe to replace in place when resuming a saved session.
    pub async fn is_chat_empty_in_db(&self, chat_id: &ChatId) -> Result<bool> {
        let _ = self.inner.db.flush().await;

        let chat_id = chat_id.clone();

        Ok(self
            .inner
            .db
            .read(move |db| is_chat_empty_in_db_read(db, &chat_id))
            .await?)
    }

    /// Reopens `chat_id` in SQLite and, in the same flushed database round-trip, optionally checks
    /// whether `check_empty_chat_id` has zero persisted transcript items and zero side chats.
    pub async fn reopen_chat_tab_with_empty_check(
        &self,
        chat_id: &ChatId,
        check_empty_chat_id: Option<&ChatId>,
    ) -> Result<(Option<ChatRecord>, bool)> {
        let _ = self.inner.db.flush().await;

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
            .inner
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
            self.inner
                .chat_runtime
                .host_events()
                .emit(HostEvent::ChatSummaryChanged {
                    chat_id: chat_id.clone(),
                });
        }

        Ok((updated, source_empty))
    }

    pub fn hibernate_chat(&self, chat_id: &ChatId, cx: &mut App) {
        self.clear_pending_chat_options(chat_id);

        let runtime = Arc::clone(&self.inner.chat_runtime);
        let epoch = runtime.begin_hibernate_chat(chat_id);
        let target = chat_id.clone();

        gpui_tokio::Tokio::handle(cx).spawn(async move {
            runtime.finish_hibernate_chat(&target, epoch).await;
        });
    }

    /// Synchronously clears the persisted hibernation flag on the runtime.
    pub fn mark_chat_resumed(&self, chat_id: &ChatId) {
        self.inner.chat_runtime.begin_resume_chat(chat_id);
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
        let Some(runtime) = self.chat_runtime() else {
            return;
        };

        let inner = Arc::clone(&self.inner);
        let start_lock = self.chat_start_lock(&chat_id);

        let dir_check = if inner.has_custom_client_factory {
            None
        } else {
            Some(
                cx.background_executor()
                    .spawn(async move { Path::new(&cwd).is_dir() }),
            )
        };

        cx.spawn(async move |cx| {
            if let Some(check) = dir_check
                && !check.await
            {
                return;
            }

            let tokio_task = cx.update(|cx| {
                Tokio::spawn(cx, async move {
                    let _start_guard = start_lock.lock().await;

                    if runtime.is_chat_live(&chat_id) {
                        return Ok(());
                    }

                    start_or_reconnect_chat(
                        &runtime,
                        &inner.db,
                        &inner.pending_options,
                        &inner.provider_option_templates,
                        &chat_id,
                        &workspace_id,
                        &provider,
                        false,
                    )
                    .await
                    .map(|_| ())
                })
            });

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
        self.inner.chat_runtime.thought_level_memory()
    }

    pub fn record_manual_thought_level(
        &self,
        provider_id: &ProviderId,
        model_slug: &str,
        thought_level: &str,
    ) {
        self.inner.chat_runtime.thought_level_memory().lock().set(
            provider_id,
            model_slug,
            thought_level,
        );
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

    pub async fn chat_saved_options(
        &self,
        chat_id: &ChatId,
    ) -> Option<(Option<String>, Option<String>, Option<String>)> {
        let chat_id = chat_id.clone();

        let record = self
            .inner
            .db
            .read(move |db| db.get_chat(&chat_id))
            .await
            .ok()
            .flatten()?;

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

    pub async fn provider_discovered_models(
        &self,
        provider_id: &ProviderId,
    ) -> Vec<DiscoveredProviderModel> {
        let _ = self.inner.db.flush().await;

        let provider_id = provider_id.clone();

        self.inner
            .db
            .read(move |db| {
                let map = db.list_provider_model_caches()?;

                Ok(map.get(&provider_id).cloned().unwrap_or_default())
            })
            .await
            .unwrap_or_default()
    }

    /// Attaches to an active or persisted conversation on the Tokio executor so neither
    /// `ActiveChat::core` locking nor cold `build_active_chat` indexing runs on the UI thread.
    pub fn attach_chat(
        &self,
        chat_id: &ChatId,
        page_size: usize,
        cx: &App,
    ) -> impl Future<Output = Result<AttachedChat>> + 'static + use<> {
        let db = self.inner.db.clone();
        let runtime = Arc::clone(&self.inner.chat_runtime);
        let chat_id = chat_id.clone();

        let task = Tokio::spawn(cx, async move {
            if let Some(active) = runtime.get_active_chat(&chat_id) {
                let (snapshot, patches_rx) = active.attach(Some(page_size));
                let preparsed_markdown = preparse_transcript_markdown(&snapshot.items);

                return Ok(AttachedChat::Live {
                    snapshot,
                    patches_rx,
                    preparsed_markdown,
                });
            }

            let _ = db.flush().await;

            let (snapshot, patches_rx) = runtime.attach_chat(&chat_id, Some(page_size)).await?;
            let preparsed_markdown = preparse_transcript_markdown(&snapshot.items);

            Ok(AttachedChat::Live {
                snapshot,
                patches_rx,
                preparsed_markdown,
            })
        });

        async move { task.await.context("attach chat task failed")? }
    }

    /// Recovers a lagged or gapped chat stream off the UI thread, preferring incremental patches
    /// from the in-memory ring buffer and falling back to a full re-attach snapshot.
    pub fn recover_chat_stream(
        &self,
        chat_id: &ChatId,
        from_revision: u64,
        page_size: usize,
        cx: &App,
    ) -> impl Future<Output = Result<RecoveredChatStream>> + 'static + use<> {
        let db = self.inner.db.clone();
        let runtime = Arc::clone(&self.inner.chat_runtime);
        let chat_id = chat_id.clone();

        let task = Tokio::spawn(cx, async move {
            if let Some(missed) = runtime.chat_patches_since(&chat_id, from_revision)
                && !missed.is_empty()
            {
                return Ok(RecoveredChatStream::Patches(missed));
            }

            if let Some(active) = runtime.get_active_chat(&chat_id) {
                let (snapshot, patches_rx) = active.attach(Some(page_size));
                let preparsed_markdown = preparse_transcript_markdown(&snapshot.items);

                return Ok(RecoveredChatStream::Snapshot(Box::new(
                    AttachedChat::Live {
                        snapshot,
                        patches_rx,
                        preparsed_markdown,
                    },
                )));
            }

            let _ = db.flush().await;

            let (snapshot, patches_rx) = runtime.attach_chat(&chat_id, Some(page_size)).await?;
            let preparsed_markdown = preparse_transcript_markdown(&snapshot.items);

            Ok(RecoveredChatStream::Snapshot(Box::new(
                AttachedChat::Live {
                    snapshot,
                    patches_rx,
                    preparsed_markdown,
                },
            )))
        });

        async move { task.await.context("recover chat stream task failed")? }
    }

    pub fn is_chat_live(&self, chat_id: &ChatId) -> bool {
        self.inner.chat_runtime.is_chat_live(chat_id)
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
        let runtime = self.chat_runtime();
        let inner = Arc::clone(&self.inner);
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
                        if inner.pending_options.lock().contains_key(&chat_id) {
                            let pre_start = PreStartChatOptions::default();

                            flush_pending_options_after_start(
                                &chat,
                                &chat_id,
                                &provider,
                                &pre_start,
                                false,
                                &inner.pending_options,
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
                            &inner.db,
                            &inner.pending_options,
                            &inner.provider_option_templates,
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
                    .map_err(|err| {
                        warn!(
                            chat_id = chat_id.as_str(),
                            provider_id = provider.id.as_str(),
                            provider_kind = provider.kind().as_str(),
                            error = %err,
                            "failed to steer prompt on active chat"
                        );

                        PromptActionError::from_chat_error(err)
                    });
            }

            active
                .submit_prompt(text, attachments, references)
                .map_err(|err| {
                    warn!(
                        chat_id = chat_id.as_str(),
                        provider_id = provider.id.as_str(),
                        provider_kind = provider.kind().as_str(),
                        error = %err,
                        "failed to submit prompt to active chat"
                    );

                    PromptActionError::from_chat_error(err)
                })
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
        let runtime = self.chat_runtime();
        let inner = Arc::clone(&self.inner);
        let start_lock = self.chat_start_lock(&chat_id);

        let tokio_task = Tokio::spawn(cx, async move {
            let Some(runtime) = runtime else {
                return Err(PromptActionError::generic("Runtime is still starting"));
            };

            let _start_guard = start_lock.lock().await;

            let started = start_or_reconnect_chat(
                &runtime,
                &inner.db,
                &inner.pending_options,
                &inner.provider_option_templates,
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
        let runtime = self.chat_runtime();

        spawn_tokio_result(
            cx,
            "Cancel task failed",
            async move {
                let Some(runtime) = runtime else {
                    return Ok(());
                };

                runtime
                    .cancel_turn(&chat_id)
                    .await
                    .map_err(|err| err.to_string())
            },
            on_result,
        );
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
        on_result: impl FnOnce(Result<RewindChatOutcome, String>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.chat_runtime();

        spawn_tokio_result(
            cx,
            "Rewind task failed",
            async move {
                let Some(runtime) = runtime else {
                    return Err("Runtime is still starting".to_string());
                };

                let mcp_servers = runtime
                    .effective_mcp_servers(&workspace_id)
                    .await
                    .unwrap_or_default();

                runtime
                    .rewind_chat(RewindChatRequest {
                        chat_id,
                        provider,
                        target_turn,
                        scope,
                        mcp_servers,
                        allow_html_file_read: false,
                    })
                    .await
                    .map_err(|err| err.to_string())
            },
            on_result,
        );
    }

    pub fn set_mode(
        &self,
        chat_id: ChatId,
        mode_id: String,
        cx: &mut App,
        on_result: impl FnOnce(Result<(), String>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.chat_runtime();
        let start_lock = self.chat_start_lock(&chat_id);
        let inner = Arc::clone(&self.inner);

        spawn_tokio_result(
            cx,
            "Set mode task failed",
            async move {
                let Some(runtime) = runtime else {
                    return Err("Runtime is still starting".to_string());
                };

                let _start_guard = start_lock.lock().await;

                if !runtime.is_chat_live(&chat_id) {
                    inner
                        .pending_options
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
            },
            on_result,
        );
    }

    pub fn set_config_option(
        &self,
        chat_id: ChatId,
        config_id: String,
        value: String,
        cx: &mut App,
        on_result: impl FnOnce(Result<(), String>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.chat_runtime();
        let start_lock = self.chat_start_lock(&chat_id);
        let inner = Arc::clone(&self.inner);

        spawn_tokio_result(
            cx,
            "Set config option task failed",
            async move {
                let Some(runtime) = runtime else {
                    return Err("Runtime is still starting".to_string());
                };

                let _start_guard = start_lock.lock().await;

                if !runtime.is_chat_live(&chat_id) {
                    debug!(
                        chat_id = chat_id.as_str(),
                        config_id = config_id.as_str(),
                        value = value.as_str(),
                        "set_config_option deferred to pending_options (chat not live)"
                    );

                    inner
                        .pending_options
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

                runtime
                    .set_config_option(&chat_id, config_id.clone(), value.clone())
                    .await
                    .map_err(|err| {
                        warn!(
                            chat_id = chat_id.as_str(),
                            config_id = config_id.as_str(),
                            value = value.as_str(),
                            error = %err,
                            "live set_config_option failed"
                        );

                        err.to_string()
                    })
            },
            on_result,
        );
    }

    fn spawn_chat_runtime(&self, cx: &App, op: impl FnOnce(Arc<ChatRuntime>) + Send + 'static) {
        let Some(runtime) = self.chat_runtime() else {
            return;
        };

        Tokio::spawn(cx, async move { op(runtime) }).detach();
    }

    fn spawn_chat_runtime_or_default<T: Default + Send + 'static>(
        &self,
        cx: &mut App,
        join_err_label: &'static str,
        op: impl FnOnce(Arc<ChatRuntime>) -> result::Result<T, ChatError> + Send + 'static,
        on_result: impl FnOnce(Result<T, String>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.chat_runtime();

        spawn_tokio_result(
            cx,
            join_err_label,
            async move {
                let Some(runtime) = runtime else {
                    return Ok(T::default());
                };

                match op(runtime) {
                    Ok(value) => Ok(value),
                    Err(err) if err.code() == DomainErrorCode::NotFound => Ok(T::default()),
                    Err(err) => Err(err.to_string()),
                }
            },
            on_result,
        );
    }

    pub fn remove_queued_prompt(&self, chat_id: &ChatId, item_id: &str, cx: &App) {
        let chat_id = chat_id.clone();
        let item_id = item_id.to_string();

        self.spawn_chat_runtime(cx, move |rt| {
            let _ = rt.remove_queued_prompt(&chat_id, &item_id);
        });
    }

    pub fn pause_queue(&self, chat_id: &ChatId, cx: &App) {
        let chat_id = chat_id.clone();

        self.spawn_chat_runtime(cx, move |rt| {
            let _ = rt.pause_queue(&chat_id);
        });
    }

    pub fn clear_queue(&self, chat_id: &ChatId, cx: &App) {
        let chat_id = chat_id.clone();

        self.spawn_chat_runtime(cx, move |rt| {
            let _ = rt.clear_queue(&chat_id);
        });
    }

    pub fn set_queued_prompt_editing(
        &self,
        chat_id: ChatId,
        item_id: String,
        editing: bool,
        cx: &mut App,
        on_result: impl FnOnce(Result<bool, String>, &mut AsyncApp) + 'static,
    ) {
        self.spawn_chat_runtime_or_default(
            cx,
            "Set queued prompt editing task failed",
            move |rt| rt.set_queued_prompt_editing(&chat_id, &item_id, editing),
            on_result,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_queued_prompt(
        &self,
        chat_id: ChatId,
        item_id: String,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        cx: &mut App,
        on_result: impl FnOnce(Result<bool, String>, &mut AsyncApp) + 'static,
    ) {
        self.spawn_chat_runtime_or_default(
            cx,
            "Update queued prompt task failed",
            move |rt| rt.update_queued_prompt(&chat_id, &item_id, text, attachments, references),
            on_result,
        );
    }

    pub fn move_queued_prompt(&self, chat_id: &ChatId, item_id: &str, delta: isize, cx: &App) {
        let chat_id = chat_id.clone();
        let item_id = item_id.to_string();

        self.spawn_chat_runtime(cx, move |rt| {
            let _ = rt.move_queued_prompt(&chat_id, &item_id, delta);
        });
    }

    pub fn steer_queued_prompt(
        &self,
        chat_id: ChatId,
        item_id: String,
        cx: &mut App,
        on_result: impl FnOnce(Result<(), String>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.chat_runtime();

        spawn_tokio_result(
            cx,
            "Steer queued prompt task failed",
            async move {
                let Some(rt) = runtime else {
                    return Err("Chat is not running".to_string());
                };

                rt.steer_queued_prompt(&chat_id, &item_id)
                    .await
                    .map_err(|err| err.to_string())
            },
            on_result,
        );
    }

    pub fn resume_queue(
        &self,
        chat_id: ChatId,
        cx: &mut App,
        on_result: impl FnOnce(Result<(), String>, &mut AsyncApp) + 'static,
    ) {
        self.spawn_chat_runtime_or_default(
            cx,
            "Resume queue task failed",
            move |rt| rt.resume_queue(&chat_id),
            on_result,
        );
    }

    pub fn set_artifact_status(
        &self,
        chat_id: &ChatId,
        artifact_id: &str,
        status: ArtifactStatus,
        cx: &App,
    ) {
        let Some(runtime) = self.chat_runtime() else {
            return;
        };

        let chat_id = chat_id.clone();
        let artifact_id = artifact_id.to_string();

        Tokio::spawn(cx, async move {
            let _ = runtime.set_artifact_status(&chat_id, &artifact_id, status);
        })
        .detach();
    }

    pub fn respond_permission(
        &self,
        chat_id: ChatId,
        permission_request_id: String,
        decision: PermissionDecision,
        cx: &mut App,
        on_result: impl FnOnce(Result<(), String>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.chat_runtime();

        spawn_tokio_result(
            cx,
            "Respond permission task failed",
            async move {
                let runtime = runtime.ok_or_else(|| "runtime is not ready".to_string())?;

                runtime
                    .respond_permission(&chat_id, &permission_request_id, decision)
                    .map_err(|err| err.to_string())
            },
            on_result,
        );
    }

    pub fn open_subagent(
        &self,
        chat_id: ChatId,
        subagent_id: SubagentId,
        page_size: Option<usize>,
        cx: &mut App,
        on_result: impl FnOnce(Option<OpenedSubagent>, &mut AsyncApp) + 'static,
    ) {
        let runtime = Arc::clone(&self.inner.chat_runtime);

        spawn_tokio_opt(
            cx,
            async move {
                runtime
                    .open_subagent(&chat_id, subagent_id, page_size)
                    .await
                    .map(|(snapshot, handle)| {
                        let preparsed_markdown = preparse_transcript_markdown(&snapshot.view.items);

                        OpenedSubagent {
                            snapshot,
                            handle,
                            preparsed_markdown,
                        }
                    })
            },
            on_result,
        );
    }

    pub fn load_subagent_page(
        &self,
        chat_id: ChatId,
        subagent_id: SubagentId,
        before_index: usize,
        page_size: usize,
        cx: &mut App,
        on_result: impl FnOnce(Option<(ChatSnapshot, PreparsedTranscriptMarkdown)>, &mut AsyncApp)
        + 'static,
    ) {
        let runtime = Arc::clone(&self.inner.chat_runtime);

        spawn_tokio_opt(
            cx,
            async move {
                runtime
                    .load_subagent_page(&chat_id, &subagent_id, before_index, page_size)
                    .await
                    .map(|snapshot| {
                        let preparsed_markdown = preparse_transcript_markdown(&snapshot.items);

                        (snapshot, preparsed_markdown)
                    })
            },
            on_result,
        );
    }

    pub fn stop_subagent(
        &self,
        chat_id: ChatId,
        subagent_id: SubagentId,
        cx: &mut App,
        on_result: impl FnOnce(Result<SubagentStopOutcome, String>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.chat_runtime();

        spawn_tokio_result(
            cx,
            "Stop subagent task failed",
            async move {
                let Some(runtime) = runtime else {
                    return Ok(SubagentStopOutcome::NotRunning);
                };

                runtime
                    .stop_subagent(&chat_id, subagent_id)
                    .await
                    .map_err(|err| err.to_string())
            },
            on_result,
        );
    }

    pub fn stop_background_task(
        &self,
        chat_id: ChatId,
        task_id: BackgroundTaskId,
        cx: &mut App,
        on_result: impl FnOnce(Result<SubagentStopOutcome, String>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.chat_runtime();

        spawn_tokio_result(
            cx,
            "Stop background task failed",
            async move {
                let Some(runtime) = runtime else {
                    return Ok(SubagentStopOutcome::NotRunning);
                };

                runtime
                    .stop_background_task(&chat_id, task_id)
                    .await
                    .map_err(|err| err.to_string())
            },
            on_result,
        );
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
        let db = self.inner.db.clone();

        cx.spawn(async move |cx| {
            let chat_id_read = chat_id.clone();

            let external_chat_id = db
                .read(move |db| db.get_chat(&chat_id_read))
                .await
                .ok()
                .flatten()
                .map(|chat| chat.external_chat_id.as_str().to_string());

            let snapshot = cx
                .background_executor()
                .spawn(async move {
                    load_background_task_output_blocking(chat_id, task, external_chat_id.as_deref())
                })
                .await;

            on_loaded(snapshot, cx);
        })
        .detach();
    }

    pub fn respond_question(
        &self,
        chat_id: ChatId,
        question_request_id: String,
        decision: QuestionDecision,
        cx: &mut App,
        on_result: impl FnOnce(Result<(), String>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.chat_runtime();
        let bridge = self.clone();

        spawn_tokio_result(
            cx,
            "Respond question task failed",
            async move {
                let runtime = runtime.ok_or_else(|| "runtime is not ready".to_string())?;

                runtime
                    .respond_question_with_resume(
                        &chat_id,
                        &question_request_id,
                        decision,
                        |workspace_id, provider| {
                            let runtime = &runtime;
                            let chat_id = &chat_id;

                            async move {
                                let start_lock = bridge.chat_start_lock(chat_id);
                                let _start_guard = start_lock.lock().await;

                                if runtime.is_chat_live(chat_id) {
                                    return Ok(());
                                }

                                start_or_reconnect_chat(
                                    runtime,
                                    &bridge.inner.db,
                                    &bridge.inner.pending_options,
                                    &bridge.inner.provider_option_templates,
                                    chat_id,
                                    &workspace_id,
                                    &provider,
                                    false,
                                )
                                .await
                                .map(|_| ())
                                .map_err(|err| ChatError::not_ready(err.message))
                            }
                        },
                    )
                    .await
                    .map_err(|err| err.to_string())
            },
            on_result,
        );
    }

    pub fn reopen_async_question(
        &self,
        chat_id: ChatId,
        message_id: String,
        cx: &mut App,
        on_result: impl FnOnce(Result<(), String>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.chat_runtime();

        spawn_tokio_result(
            cx,
            "Reopen async question task failed",
            async move {
                let runtime = runtime.ok_or_else(|| "runtime is not ready".to_string())?;

                runtime
                    .reopen_async_question(&chat_id, &message_id)
                    .map_err(|err| err.to_string())
            },
            on_result,
        );
    }

    pub fn respond_url(
        &self,
        chat_id: ChatId,
        elicitation_request_id: String,
        decision: UrlDecision,
        cx: &mut App,
        on_result: impl FnOnce(Result<(), String>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.chat_runtime();

        spawn_tokio_result(
            cx,
            "Respond url task failed",
            async move {
                let runtime = runtime.ok_or_else(|| "runtime is not ready".to_string())?;

                runtime
                    .respond_url(&chat_id, &elicitation_request_id, decision)
                    .map_err(|err| err.to_string())
            },
            on_result,
        );
    }
}

fn is_chat_empty_in_db_read(
    db: DbRead<'_>,
    chat_id: &ChatId,
) -> result::Result<bool, StorageError> {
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
        chat_kind: Some(ChatKind::Side),
        parent_chat_id: Some(chat_id.clone()),
    })?;

    Ok(side_chats.is_empty())
}
