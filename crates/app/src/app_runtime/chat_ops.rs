//! Chat lifecycle, live session attachment, prompt submission, queue control, and interaction dispatch.

use std::future::Future;
use std::path::Path;
use std::result;
use std::sync::Arc;

use anyhow::Result;
use gpui::{App, AppContext, AsyncApp};
use gpui_tokio::Tokio;
use nmd_base::error::DomainErrorCode;
use nmd_base::id::{BackgroundTaskId, ChatId, ProviderId, SubagentId, WorkspaceId};
use nmd_chat::active_chat::ActiveChat;
use nmd_chat::error::ChatError;
use nmd_chat::load_background_task_output_blocking;
use nmd_chat::provider_ops::{PendingChatOptions, sanitize_endpoint_for_log};
use nmd_chat::runtime::{
    ChatRuntime, ChatTabOp, CommitMode, RewindChatRequest, new_local_chat_record,
};
use nmd_chat_ui::{PreparsedChatSnapshot, PreparsedHistoryItems};
#[cfg(test)]
use nmd_protocol::chat::TranscriptItem;
use nmd_protocol::chat::{
    ArtifactStatus, BackgroundTask, BackgroundTaskOutputSnapshot, BlobRef, ChatConfigOption,
    ChatPhase, FileReference, PermissionDecision, QuestionDecision, RewindChatOutcome, RewindScope,
    StoredComposerDraft, SubagentStopOutcome, UrlDecision,
};
use nmd_protocol::provider::DiscoveredProviderModel;
use nmd_protocol::workspace::ChatType;
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::{ChatListFilter, ChatRecord};
use nmd_storage::{CoalesceKey, Database};
use tokio::sync::Mutex as AsyncMutex;
use tracing::{debug, warn};

use super::session_startup::{
    PreStartChatOptions, find_config_option, find_config_option_value,
    flush_pending_options_after_start, is_thought_key, start_or_reconnect_chat,
    store_provider_option_template,
};
use super::{
    AppRuntime, AttachedChat, OpenedSubagent, PromptActionError, RecoveredChatStream, bridge_tokio,
    bridge_tokio_err, call_tokio, now_ms,
};

const RUNTIME_STARTING_ERR: &str = "Runtime is still starting";
const RUNTIME_NOT_READY_ERR: &str = "runtime is not ready";

macro_rules! runtime_chat_ops {
    (
        $(fire $f_fn:ident($($fa:ident: $ft:ty $(=> $fconv:expr)?),*) => |$frt:ident, $fid:ident| $fbody:expr;)*
        $(or_default $d_fn:ident($($da:ident: $dt:ty),*) -> $dret:ty, $dlabel:literal => |$drt:ident, $did:ident| $dbody:expr;)*
        $(ready $r_fn:ident($($ra:ident: $rt_ty:ty),*) -> $rret:ty, $rlabel:literal, $rnot:expr => |$rrt:ident, $rid:ident| $rbody:expr;)*
    ) => {
        $(
            pub fn $f_fn(&self, $fid: &ChatId $(, $fa: $ft)*, cx: &App) {
                let $fid = $fid.clone();
                $($(let $fa = $fconv;)?)*
                self.spawn_chat_runtime(cx, move |$frt| {
                    let _ = $fbody;
                });
            }
        )*
        $(
            #[allow(clippy::too_many_arguments)]
            pub fn $d_fn(
                &self,
                $did: ChatId,
                $($da: $dt,)*
                cx: &mut App,
                on_result: impl FnOnce(Result<$dret, String>, &mut AsyncApp) + 'static,
            ) {
                self.spawn_chat_runtime_or_default(cx, $dlabel, move |$drt| $dbody, on_result);
            }
        )*
        $(
            pub fn $r_fn(
                &self,
                $rid: ChatId,
                $($ra: $rt_ty,)*
                cx: &mut App,
                on_result: impl FnOnce(Result<$rret, String>, &mut AsyncApp) + 'static,
            ) {
                self.bridge_ready_runtime(
                    cx,
                    $rlabel,
                    || $rnot,
                    move |$rrt| async move { $rbody },
                    on_result,
                );
            }
        )*
    };
}

impl AppRuntime {
    pub(super) async fn start_or_reconnect_chat_with(
        &self,
        runtime: &Arc<ChatRuntime>,
        chat_id: &ChatId,
        workspace_id: &WorkspaceId,
        provider: &ProviderConfig,
        force_reconnect: bool,
    ) -> Result<Arc<ActiveChat>, PromptActionError> {
        start_or_reconnect_chat(
            runtime,
            &self.inner.db,
            &self.inner.pending_options,
            &self.inner.provider_option_templates,
            chat_id,
            workspace_id,
            provider,
            force_reconnect,
        )
        .await
    }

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

        let record = new_local_chat_record(workspace_id, provider, cwd, title.as_deref());
        self.inner
            .chat_runtime
            .register_new_local_chat(record.clone(), provider);

        debug!(
            chat_id = record.chat_id.as_str(),
            provider_id = provider.id.as_str(),
            provider_kind = provider.ty().as_str(),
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

    pub fn persist_local_chat(&self, record: ChatRecord) {
        let _ = self
            .inner
            .chat_runtime
            .commit_local_chat(record, CommitMode::Detached);
    }

    pub fn register_dormant_local_chat(&self, record: ChatRecord, provider: &ProviderConfig) {
        self.inner
            .chat_runtime
            .register_new_local_chat(record, provider);
    }

    fn close_live_chat_async(&self, chat_id: &ChatId, persist_checkpoint: bool, cx: &App) {
        if let Some(runtime) = self.chat_runtime() {
            let target = chat_id.clone();
            self.spawn_detached_tokio(cx, async move {
                runtime
                    .close_chat_without_db(&target, persist_checkpoint)
                    .await;
            });
        }
    }

    pub fn discard_unpersisted_chat(&self, chat_id: &ChatId, cx: &mut App) {
        self.clear_pending_chat_options(chat_id);
        self.inner.chat_start_locks.lock().remove(chat_id);
        self.close_live_chat_async(chat_id, false, cx);
    }

    pub fn update_unpersisted_chat_provider(&self, chat_id: &ChatId, provider: &ProviderConfig) {
        self.clear_pending_chat_options(chat_id);
        self.inner.chat_runtime.update_dormant_chat_provider(
            chat_id,
            provider.id.clone(),
            provider.ty(),
        );
    }

    pub fn apply_live_chat_custom_title(
        &self,
        chat_id: &ChatId,
        custom_title: Option<&str>,
    ) -> (Option<String>, u64) {
        let title = self
            .inner
            .chat_runtime
            .get_active_chat(chat_id)
            .map(|active| active.apply_custom_title(custom_title));
        (title, now_ms())
    }

    pub fn fork_local_chat(
        &self,
        source_chat_id: &ChatId,
        title: Option<String>,
        up_to_turn: Option<u32>,
        cx: &App,
    ) -> impl Future<Output = Result<ChatRecord>> + 'static + use<> {
        let source_chat_id = source_chat_id.clone();

        self.call_runtime(
            cx,
            true,
            "fork local chat task failed",
            move |rt| async move { rt.fork_local_chat(&source_chat_id, title, up_to_turn).await },
        )
    }

    pub fn create_side_chat(
        &self,
        parent_chat_id: &ChatId,
        title: Option<String>,
        cx: &App,
    ) -> impl Future<Output = Result<ChatRecord>> + 'static + use<> {
        let parent_chat_id = parent_chat_id.clone();

        self.call_runtime(
            cx,
            true,
            "create side chat task failed",
            move |rt| async move { rt.create_side_chat(&parent_chat_id, title).await },
        )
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
                    chat_type: Some(ChatType::Side),
                    parent_chat_id: Some(parent_chat_id),
                    ..ChatListFilter::default()
                })
            })
            .await?)
    }

    pub fn promote_side_chat(
        &self,
        side_chat_id: &ChatId,
        cx: &App,
    ) -> impl Future<Output = Result<Option<ChatRecord>>> + 'static + use<> {
        let side_chat_id = side_chat_id.clone();

        self.call_runtime(
            cx,
            true,
            "promote side chat task failed",
            move |rt| async move { rt.promote_side_chat(&side_chat_id).await },
        )
    }

    pub fn rename_chat(
        &self,
        chat_id: &ChatId,
        custom_title: Option<&str>,
    ) -> (Option<String>, u64) {
        let (title, now, _commit) =
            self.inner
                .chat_runtime
                .commit_chat_rename(chat_id, custom_title, CommitMode::Detached);
        (title, now)
    }

    pub fn update_chat_provider(&self, chat_id: &ChatId, provider: &ProviderConfig) {
        self.clear_pending_chat_options(chat_id);

        let (chat_id_write, provider_id, provider_kind, now) = (
            chat_id.clone(),
            provider.id.clone(),
            provider.ty(),
            now_ms(),
        );

        self.db_write_detached(move |db| {
            let Some(mut record) = db.read().get_chat(&chat_id_write)? else {
                return Ok(());
            };

            record.provider_id = Some(provider_id);
            record.provider_type = provider_kind;
            record.last_mode_id = None;
            record.last_model_id = None;
            record.last_thought_level = None;
            record.updated_at_ms = now;

            db.upsert_chat(&record)
        });

        self.inner.chat_runtime.update_dormant_chat_provider(
            chat_id,
            provider.id.clone(),
            provider.ty(),
        );
    }

    /// Persists or deletes a chat's composer draft through the coalesced SQLite write queue.
    pub fn save_draft(&self, chat_id: &ChatId, draft: StoredComposerDraft) {
        let (chat_id_write, now) = (chat_id.clone(), now_ms());

        self.db_write_coalesced(CoalesceKey::ChatDraft(chat_id.clone()), move |db| {
            if draft.is_empty() {
                return db.delete_draft(&chat_id_write);
            }
            if db.read().get_chat(&chat_id_write)?.is_none() {
                return Ok(());
            }

            db.set_draft(&chat_id_write, &draft, now)
        });
    }

    pub fn delete_draft(&self, chat_id: &ChatId) {
        self.save_draft(chat_id, StoredComposerDraft::default());
    }

    pub fn cancel_pending_draft_write(&self, chat_id: &ChatId) {
        self.db_write_coalesced(CoalesceKey::ChatDraft(chat_id.clone()), |_| Ok(()));
    }

    pub fn delete_chat_record(&self, chat_id: &ChatId, cx: &mut App) {
        self.clear_pending_chat_options(chat_id);
        self.cancel_pending_draft_write(chat_id);
        self.inner.chat_start_locks.lock().remove(chat_id);
        self.close_live_chat_async(chat_id, false, cx);

        let _ = self.inner.chat_runtime.commit_chat_tab_op(
            chat_id,
            ChatTabOp::Delete,
            CommitMode::Detached,
        );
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

        let (live_has_items, live_options) = self
            .chat_runtime()
            .and_then(|rt| rt.get_active_chat(chat_id))
            .map_or((false, Vec::new()), |active| {
                (active.transcript_item_count() > 0, active.config_options())
            });

        let pending_opt = |pred: fn(&str) -> bool| {
            old_pending.as_ref().and_then(|pending| {
                pending
                    .config_options
                    .iter()
                    .find(|(id, _)| pred(id))
                    .map(|(_, val)| val.clone())
            })
        };

        let inherited_mode = old_pending
            .as_ref()
            .and_then(|pending| pending.mode.clone())
            .or_else(|| find_config_option_value(&live_options, "mode"))
            .or(saved_mode);

        let inherited_model = pending_opt(|id| id.eq_ignore_ascii_case("model"))
            .or_else(|| find_config_option_value(&live_options, "model"))
            .or(saved_model);

        let inherited_thought = pending_opt(is_thought_key)
            .or_else(|| {
                live_options
                    .iter()
                    .find(|opt| opt.is_thought_level())
                    .map(|opt| opt.current_value.trim().to_string())
                    .filter(|val| !val.is_empty())
            })
            .or(saved_thought_level);

        let mut record = new_local_chat_record(&workspace_id, provider, cwd, None);
        let now = record.created_at_ms;

        if let Some(tab_order) = old_unpersisted_tab_order {
            record.tab_order = tab_order;
        }

        record.last_mode_id = inherited_mode.clone();
        record.last_model_id = inherited_model.clone();
        record.last_thought_level = inherited_thought.clone();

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
                if !id.eq_ignore_ascii_case("model") && !is_thought_key(&id) {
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
            let _ = self.inner.chat_runtime.commit_close_or_delete_empty_chat(
                chat_id,
                live_has_items,
                now,
                CommitMode::Detached,
            );
        }

        self.inner
            .chat_runtime
            .register_new_local_chat(record.clone(), provider);
        self.close_live_chat_async(chat_id, live_has_items, cx);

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
                    chat_type: Some(ChatType::Main),
                    parent_chat_id: None,
                    ..ChatListFilter::default()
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

    fn close_or_archive_chat(&self, chat_id: &ChatId, op: ChatTabOp, cx: &App) {
        self.clear_pending_chat_options(chat_id);
        self.delete_draft(chat_id);

        if let Some(runtime) = self.chat_runtime() {
            let target = chat_id.clone();

            self.spawn_detached_tokio(cx, async move {
                match op {
                    ChatTabOp::Close => runtime.close_chat(&target).await,
                    ChatTabOp::Archive => runtime.archive_chat(&target).await,
                    ChatTabOp::Delete => {
                        let _ = runtime.delete_chat(&target).await;
                    }
                }
            });

            return;
        }

        let _ = self
            .inner
            .chat_runtime
            .commit_chat_tab_op(chat_id, op, CommitMode::Detached);
    }

    pub fn close_chat_tab(&self, chat_id: &ChatId, cx: &mut App) {
        self.close_or_archive_chat(chat_id, ChatTabOp::Close, cx);
    }

    pub fn set_chat_pinned(&self, chat_id: &ChatId, pinned: bool, updated_at_ms: u64) {
        let chat_id_write = chat_id.clone();
        self.db_write_detached(move |db| db.set_chat_pinned(&chat_id_write, pinned, updated_at_ms));
    }

    pub fn archive_chat(&self, chat_id: &ChatId, cx: &mut App) {
        self.close_or_archive_chat(chat_id, ChatTabOp::Archive, cx);
    }

    pub fn chat_has_live_items(&self, chat_id: &ChatId) -> bool {
        self.chat_runtime()
            .and_then(|rt| rt.get_active_chat(chat_id))
            .is_some_and(|active| active.transcript_item_count() > 0)
    }

    pub async fn is_chat_empty_in_db(&self, chat_id: &ChatId) -> Result<bool> {
        Ok(self.inner.chat_runtime.is_chat_empty_in_db(chat_id).await?)
    }

    pub async fn reopen_chat_tab_with_empty_check(
        &self,
        chat_id: &ChatId,
        check_empty_chat_id: Option<&ChatId>,
    ) -> Result<(Option<ChatRecord>, bool)> {
        Ok(self
            .inner
            .chat_runtime
            .reopen_chat_tab_with_empty_check(chat_id, check_empty_chat_id)
            .await?)
    }

    pub fn hibernate_chat(&self, chat_id: &ChatId, cx: &mut App) {
        self.clear_pending_chat_options(chat_id);
        let runtime = Arc::clone(&self.inner.chat_runtime);
        let epoch = runtime.begin_hibernate_chat(chat_id);
        let target = chat_id.clone();
        self.spawn_detached_tokio(cx, async move {
            runtime.finish_hibernate_chat(&target, epoch).await;
        });
    }

    pub fn mark_chat_resumed(&self, chat_id: &ChatId) {
        self.inner.chat_runtime.begin_resume_chat(chat_id);
    }

    /// Quietly warms up a resumed chat's harness in the background without altering its UI phase
    /// to `Starting`.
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

        let bridge = self.clone();
        let start_lock = self.chat_start_lock(&chat_id);
        let dir_check = (!self.inner.has_custom_client_factory)
            .then(|| cx.background_spawn(async move { Path::new(&cwd).is_dir() }));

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

                    bridge
                        .start_or_reconnect_chat_with(
                            &runtime,
                            &chat_id,
                            &workspace_id,
                            &provider,
                            false,
                        )
                        .await
                        .map(|_| ())
                })
            });

            let outcome = tokio_task.await.unwrap_or_else(|err| {
                Err(PromptActionError::generic(format!(
                    "Warm chat task failed: {err}"
                )))
            });
            on_result(outcome, cx);
        })
        .detach();
    }

    pub fn peek_sticky_thought_level(
        &self,
        provider_id: &ProviderId,
        model_slug: &str,
    ) -> Option<String> {
        self.inner
            .chat_runtime
            .thought_level_memory()
            .lock()
            .peek(provider_id, model_slug)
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

    fn clear_pending_chat_options(&self, chat_id: &ChatId) {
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

    pub(super) fn chat_start_lock(&self, chat_id: &ChatId) -> Arc<AsyncMutex<()>> {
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
        options: &[ChatConfigOption],
    ) {
        store_provider_option_template(&self.inner.provider_option_templates, provider_id, options);
    }

    pub fn provider_option_template(
        &self,
        provider_id: &ProviderId,
    ) -> Option<Arc<[ChatConfigOption]>> {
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
                Ok(db
                    .get_provider_model_cache(&provider_id)?
                    .unwrap_or_default())
            })
            .await
            .unwrap_or_default()
    }

    pub fn attach_chat(
        &self,
        chat_id: &ChatId,
        page_size: usize,
        cx: &App,
    ) -> impl Future<Output = Result<AttachedChat>> + 'static + use<> {
        let (db, runtime, chat_id) = (
            self.inner.db.clone(),
            Arc::clone(&self.inner.chat_runtime),
            chat_id.clone(),
        );

        call_tokio(cx, "attach chat task failed", async move {
            attach_or_load_chat(&runtime, &db, &chat_id, page_size).await
        })
    }

    pub fn recover_chat_stream(
        &self,
        chat_id: &ChatId,
        from_revision: u64,
        page_size: usize,
        cx: &App,
    ) -> impl Future<Output = Result<RecoveredChatStream>> + 'static + use<> {
        let (db, runtime, chat_id) = (
            self.inner.db.clone(),
            Arc::clone(&self.inner.chat_runtime),
            chat_id.clone(),
        );

        call_tokio(cx, "recover chat stream task failed", async move {
            if let Some(missed) = runtime.chat_patches_since(&chat_id, from_revision)
                && !missed.is_empty()
            {
                return Ok(RecoveredChatStream::Patches(missed));
            }

            let attached = attach_or_load_chat(&runtime, &db, &chat_id, page_size).await?;
            Ok(RecoveredChatStream::Snapshot(Box::new(attached)))
        })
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
        let bridge = self.clone();
        let start_lock = self.chat_start_lock(&chat_id);

        bridge_tokio_err(
            cx,
            async move {
                let runtime =
                    runtime.ok_or_else(|| PromptActionError::generic(RUNTIME_STARTING_ERR))?;

                let active = {
                    let _start_guard = start_lock.lock().await;

                    match runtime.get_active_chat(&chat_id) {
                        Some(chat) if chat.is_live() && chat.phase() != ChatPhase::AuthRequired => {
                            if bridge.inner.pending_options.lock().contains_key(&chat_id) {
                                flush_pending_options_after_start(
                                    &chat,
                                    &chat_id,
                                    &provider,
                                    &PreStartChatOptions::default(),
                                    false,
                                    &bridge.inner.pending_options,
                                )
                                .await?;
                            }

                            chat
                        }
                        maybe_chat => {
                            let force_reconnect = maybe_chat
                                .as_ref()
                                .is_some_and(|chat| chat.phase() == ChatPhase::AuthRequired);

                            bridge
                                .start_or_reconnect_chat_with(
                                    &runtime,
                                    &chat_id,
                                    &workspace_id,
                                    &provider,
                                    force_reconnect,
                                )
                                .await?
                        }
                    }
                };

                let live_options = active.config_options();
                let active_model = find_config_option(&live_options, "model")
                    .map(|opt| opt.current_value.as_str());

                debug!(
                    chat_id = chat_id.as_str(),
                    provider_id = provider.id.as_str(),
                    provider_kind = provider.ty().as_str(),
                    active_model = ?active_model,
                    steer,
                    "submitting prompt to active chat"
                );

                let should_steer = steer
                    && matches!(
                        active.phase(),
                        ChatPhase::Prompting | ChatPhase::AwaitingPermission
                    );

                let result = if should_steer {
                    active.steer_prompt(text, attachments, references).await
                } else {
                    active.submit_prompt(text, attachments, references)
                };

                result.map_err(|err| {
                    warn!(
                        chat_id = chat_id.as_str(),
                        provider_id = provider.id.as_str(),
                        provider_kind = provider.ty().as_str(),
                        steer = should_steer,
                        error = %err,
                        "failed to dispatch prompt to active chat"
                    );

                    PromptActionError::from_chat_error(err)
                })
            },
            |err| PromptActionError::generic(format!("Prompt task failed: {err}")),
            on_result,
        );
    }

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
        let bridge = self.clone();
        let start_lock = self.chat_start_lock(&chat_id);

        bridge_tokio_err(
            cx,
            async move {
                let runtime =
                    runtime.ok_or_else(|| PromptActionError::generic(RUNTIME_STARTING_ERR))?;
                let _start_guard = start_lock.lock().await;

                let started = bridge
                    .start_or_reconnect_chat_with(
                        &runtime,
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
            },
            |err| PromptActionError::generic(format!("Reconnect task failed: {err}")),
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
        self.bridge_ready_runtime(
            cx,
            "Rewind task failed",
            || Err(RUNTIME_STARTING_ERR.to_string()),
            move |rt| async move {
                let mcp_servers = rt
                    .effective_mcp_servers(&workspace_id)
                    .await
                    .unwrap_or_default();

                rt.rewind_chat(RewindChatRequest {
                    chat_id,
                    provider,
                    target_turn,
                    scope,
                    mcp_servers,
                    allow_html_file_read: false,
                })
                .await
            },
            on_result,
        );
    }

    fn dispatch_live_or_pending_option<F, Fut>(
        &self,
        chat_id: ChatId,
        join_err_label: &'static str,
        cx: &mut App,
        queue_pending: impl FnOnce(&mut PendingChatOptions) + Send + 'static,
        apply_live: F,
        on_result: impl FnOnce(Result<(), String>, &mut AsyncApp) + 'static,
    ) where
        F: FnOnce(Arc<ChatRuntime>, ChatId) -> Fut + Send + 'static,
        Fut: Future<Output = result::Result<(), String>> + Send + 'static,
    {
        let runtime = self.chat_runtime();
        let start_lock = self.chat_start_lock(&chat_id);
        let inner = Arc::clone(&self.inner);

        bridge_tokio_err(
            cx,
            async move {
                let runtime = runtime.ok_or_else(|| RUNTIME_STARTING_ERR.to_string())?;
                let _start_guard = start_lock.lock().await;

                if !runtime.is_chat_live(&chat_id) {
                    queue_pending(inner.pending_options.lock().entry(chat_id).or_default());
                    return Ok(());
                }

                apply_live(runtime, chat_id).await
            },
            move |err| format!("{join_err_label}: {err}"),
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
        let mode_for_live = mode_id.clone();

        self.dispatch_live_or_pending_option(
            chat_id,
            "Set mode task failed",
            cx,
            move |pending| pending.set_mode(mode_id),
            move |rt, id| async move {
                rt.set_mode(&id, mode_for_live)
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
        let (cid_for_pending, val_for_pending, chat_id_log) =
            (config_id.clone(), value.clone(), chat_id.clone());

        self.dispatch_live_or_pending_option(
            chat_id,
            "Set config option task failed",
            cx,
            move |pending| {
                debug!(
                    chat_id = chat_id_log.as_str(),
                    config_id = cid_for_pending.as_str(),
                    value = val_for_pending.as_str(),
                    "set_config_option deferred to pending_options (chat not live)"
                );

                pending.set_config_option(cid_for_pending, val_for_pending);
            },
            move |rt, id| async move {
                debug!(
                    chat_id = id.as_str(),
                    config_id = config_id.as_str(),
                    value = value.as_str(),
                    "dispatching live set_config_option"
                );

                rt.set_config_option(&id, config_id.clone(), value.clone())
                    .await
                    .map_err(|err| {
                        warn!(
                            chat_id = id.as_str(),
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
        if let Some(runtime) = self.chat_runtime() {
            self.spawn_detached_tokio(cx, async move { op(runtime) });
        }
    }

    fn spawn_chat_runtime_or_default<T: Default + Send + 'static>(
        &self,
        cx: &mut App,
        join_err_label: &'static str,
        op: impl FnOnce(Arc<ChatRuntime>) -> result::Result<T, ChatError> + Send + 'static,
        on_result: impl FnOnce(Result<T, String>, &mut AsyncApp) + 'static,
    ) {
        self.bridge_ready_runtime(
            cx,
            join_err_label,
            || Ok(T::default()),
            move |rt| async move {
                match op(rt) {
                    Ok(value) => Ok(value),
                    Err(err) if err.code() == DomainErrorCode::NotFound => Ok(T::default()),
                    Err(err) => Err(err),
                }
            },
            on_result,
        );
    }

    runtime_chat_ops! {
        fire remove_queued_prompt(item_id: &str => item_id.to_owned()) => |rt, chat_id| rt.remove_queued_prompt(&chat_id, &item_id);
        fire pause_queue() => |rt, chat_id| rt.pause_queue(&chat_id);
        fire clear_queue() => |rt, chat_id| rt.clear_queue(&chat_id);
        fire move_queued_prompt(item_id: &str => item_id.to_owned(), delta: isize) => |rt, chat_id| rt.move_queued_prompt(&chat_id, &item_id, delta);
        fire set_artifact_status(artifact_id: &str => artifact_id.to_owned(), status: ArtifactStatus) => |rt, chat_id| rt.set_artifact_status(&chat_id, &artifact_id, status);

        or_default set_queued_prompt_editing(item_id: String, editing: bool) -> bool, "Set queued prompt editing task failed" => |rt, chat_id| rt.set_queued_prompt_editing(&chat_id, &item_id, editing);
        or_default update_queued_prompt(item_id: String, text: String, attachments: Vec<BlobRef>, references: Vec<FileReference>) -> bool, "Update queued prompt task failed" => |rt, chat_id| rt.update_queued_prompt(&chat_id, &item_id, text, attachments, references);
        or_default resume_queue() -> (), "Resume queue task failed" => |rt, chat_id| rt.resume_queue(&chat_id);

        ready cancel_turn() -> (), "Cancel task failed", Ok(()) => |rt, chat_id| rt.cancel_turn(&chat_id).await;
        ready steer_queued_prompt(item_id: String) -> (), "Steer queued prompt task failed", Err("Chat is not running".to_string()) => |rt, chat_id| rt.steer_queued_prompt(&chat_id, &item_id).await;
        ready stop_subagent(subagent_id: SubagentId) -> SubagentStopOutcome, "Stop subagent task failed", Ok(SubagentStopOutcome::NotRunning) => |rt, chat_id| rt.stop_subagent(&chat_id, subagent_id).await;
        ready stop_background_task(task_id: BackgroundTaskId) -> SubagentStopOutcome, "Stop background task failed", Ok(SubagentStopOutcome::NotRunning) => |rt, chat_id| rt.stop_background_task(&chat_id, task_id).await;
        ready respond_permission(permission_request_id: String, decision: PermissionDecision) -> (), "Respond permission task failed", Err(RUNTIME_NOT_READY_ERR.to_string()) => |rt, chat_id| rt.respond_permission(&chat_id, &permission_request_id, decision);
        ready reopen_async_question(message_id: String) -> (), "Reopen async question task failed", Err(RUNTIME_NOT_READY_ERR.to_string()) => |rt, chat_id| rt.reopen_async_question(&chat_id, &message_id);
        ready respond_url(elicitation_request_id: String, decision: UrlDecision) -> (), "Respond url task failed", Err(RUNTIME_NOT_READY_ERR.to_string()) => |rt, chat_id| rt.respond_url(&chat_id, &elicitation_request_id, decision);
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

        bridge_tokio(
            cx,
            async move {
                runtime
                    .open_subagent(&chat_id, subagent_id, page_size)
                    .await
                    .map(|(snapshot, handle)| OpenedSubagent {
                        subagent_id: snapshot.subagent_id,
                        summary: snapshot.summary,
                        prepared_view: PreparsedChatSnapshot::new(snapshot.view),
                        handle,
                    })
            },
            |res| res.ok().flatten(),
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
        on_result: impl FnOnce(Option<(PreparsedHistoryItems, usize, usize)>, &mut AsyncApp) + 'static,
    ) {
        let runtime = Arc::clone(&self.inner.chat_runtime);

        bridge_tokio(
            cx,
            async move {
                runtime
                    .load_subagent_page(&chat_id, &subagent_id, before_index, page_size)
                    .await
                    .map(|snapshot| {
                        let start_index = snapshot.cursor.start_index;
                        let total_items = snapshot.cursor.total_items;

                        (
                            PreparsedHistoryItems::new(snapshot.items),
                            start_index,
                            total_items,
                        )
                    })
            },
            |res| res.ok().flatten(),
            on_result,
        );
    }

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
                .background_spawn(async move {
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
        let bridge = self.clone();

        self.bridge_ready_runtime(
            cx,
            "Respond question task failed",
            || Err(RUNTIME_NOT_READY_ERR.to_string()),
            move |runtime| async move {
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

                                bridge
                                    .start_or_reconnect_chat_with(
                                        runtime,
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
            },
            on_result,
        );
    }
}

async fn attach_or_load_chat(
    runtime: &ChatRuntime,
    db: &Database,
    chat_id: &ChatId,
    page_size: usize,
) -> Result<AttachedChat> {
    let (snapshot, patches_rx) = if let Some(active) = runtime.get_active_chat(chat_id) {
        active.attach(Some(page_size))
    } else {
        let _ = db.flush().await;
        runtime.attach_chat(chat_id, Some(page_size)).await?
    };

    Ok(AttachedChat::Live {
        prepared_snapshot: PreparsedChatSnapshot::new(snapshot),
        patches_rx,
    })
}
