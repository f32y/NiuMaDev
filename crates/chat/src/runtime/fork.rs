//! Chat forking (native session fork and local transcript handoff fork) and DB rename helpers.

use std::sync::Arc;

use nmd_base::FieldUpdate;
use nmd_base::id::{ChatId, ExternalChatId, ProviderId, TranscriptItemId};
use nmd_protocol::bot::BotSessionMeta;
use nmd_protocol::chat::{ChatBackendMeta, PendingNativeFork, TranscriptItem};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::{ChatLifecycle, ChatType};
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::{
    ChatDeleteOptions, ChatRecord, ChatRecordUpdate, TranscriptSliceFilter,
};
use nmd_storage::{DbWrite, StorageError, TranscriptStorageTarget};
use uuid::Uuid;

use crate::active_chat::ActiveChat;
use crate::agent_client::normalize_chat_title;
use crate::error::ChatError;
use crate::handoff::{DEFAULT_HANDOFF_CHAR_BUDGET, build_fork_handoff_digest};
use crate::runtime::{
    ChatRuntime, ForkChatRequest, MAX_LOADED_TRANSCRIPT_ITEMS, ResumeChatRequest,
};
use crate::time::now_ms;

fn forked_bot_session_meta(source: Option<&BotSessionMeta>) -> Option<BotSessionMeta> {
    source.map(|meta| BotSessionMeta {
        bot_id: meta.bot_id.clone(),
        mode: meta.mode,
        is_home_chat: false,
        is_worker_session: meta.is_worker_session,
        automation_id: None,
        automation_run_id: None,
    })
}

impl ChatRuntime {
    pub(super) async fn is_pending_native_fork_eligible(
        &self,
        pending: &PendingNativeFork,
        provider: &ProviderConfig,
    ) -> bool {
        if pending.source_provider_id != provider.id.as_str()
            || pending.source_provider_type != provider.ty()
            || pending.source_external_chat_id.starts_with("local-")
        {
            return false;
        }

        let source_chat_id = ChatId::from(pending.source_chat_id.clone());

        if let Some(source_active) = self.get_active_chat(&source_chat_id)
            && ((source_active.is_live() && source_active.phase().is_working())
                || source_active.external_chat_id().as_str() != pending.source_external_chat_id
                || source_active.last_item_id().as_deref()
                    != pending.source_last_item_id.as_deref())
        {
            return false;
        }

        let expected_ext_id = pending.source_external_chat_id.clone();
        let expected_total = pending.source_total_items;
        let expected_last_id = pending.source_last_item_id.clone();

        self.db
            .read(move |db| {
                let Some(source_record) = db.get_chat(&source_chat_id)? else {
                    return Ok(false);
                };

                if source_record.external_chat_id.as_str() != expected_ext_id {
                    return Ok(false);
                }

                let tail = db.load_transcript_page(
                    TranscriptStorageTarget::Main(&source_chat_id),
                    None,
                    1,
                )?;

                Ok(tail.total_items == expected_total
                    && tail.items.last().map(|item| item.id().as_str())
                        == expected_last_id.as_deref())
            })
            .await
            .unwrap_or(false)
    }

    async fn fork_in_db(
        &self,
        source_chat_id: &ChatId,
        mut options: LocalForkOptions,
    ) -> Result<ChatRecord, ChatError> {
        options.allow_native_fork = true;

        if let Some(active) = self.get_active_chat(source_chat_id)
            && active.is_live()
        {
            options.allow_native_fork = !active.phase().is_working();
            active.checkpoint_to_storage().await;
        }

        let source_id = source_chat_id.clone();

        self.db
            .try_write(move |db| fork_local_chat_in_db_with_options(db, &source_id, options))
            .await
    }

    pub async fn fork_chat(&self, request: ForkChatRequest) -> Result<Arc<ActiveChat>, ChatError> {
        let record = self
            .fork_in_db(
                &request.source_chat_id,
                LocalForkOptions {
                    title: None,
                    up_to_turn: None,
                    max_seq_inclusive: request.max_seq_inclusive,
                    allow_native_fork: true,
                    target_chat_type: Some(ChatType::Main),
                    target_provider: Some((request.provider.id.clone(), request.provider.ty())),
                    copy_transcript: true,
                },
            )
            .await?;

        let created_id = record.chat_id.clone();

        match self
            .resume_chat(ResumeChatRequest {
                chat_id: created_id.clone(),
                provider: request.provider,
                mcp_servers: request.mcp_servers,
                allow_html_file_read: request.allow_html_file_read,
                bot_context: None,
            })
            .await
        {
            Ok(active) => Ok(active),
            Err(error) => {
                let _ = self
                    .db
                    .write(move |db| db.delete_chat(&created_id, &ChatDeleteOptions::default()))
                    .await;
                Err(error)
            }
        }
    }

    /// Duplicates a persisted chat record and its transcript history up to an optional turn
    /// without requiring a live CLI, generating a context handoff digest for the forked branch.
    pub async fn fork_local_chat(
        &self,
        source_chat_id: &ChatId,
        title: Option<String>,
        up_to_turn: Option<u32>,
    ) -> Result<ChatRecord, ChatError> {
        self.fork_local_and_emit(source_chat_id, title, up_to_turn, None, true)
            .await
    }

    /// Creates a `ChatType::Side` conversation branched from `source_chat_id` without interrupting
    /// a running source chat. Does not copy parent transcript rows into the side chat; context is
    /// inherited via native fork (when idle and supported) or a read-only `ChatType::Side` digest.
    pub async fn create_side_chat(
        &self,
        source_chat_id: &ChatId,
        title: Option<String>,
    ) -> Result<ChatRecord, ChatError> {
        self.fork_local_and_emit(source_chat_id, title, None, Some(ChatType::Side), false)
            .await
    }

    /// Promotes a `ChatType::Side` chat into a regular `ChatType::Main` conversation.
    pub async fn promote_side_chat(
        &self,
        side_chat_id: &ChatId,
    ) -> Result<Option<ChatRecord>, ChatError> {
        let chat_id_write = side_chat_id.clone();
        let now = now_ms();

        let updated = self
            .db
            .write(move |db| {
                let patch = ChatRecordUpdate {
                    chat_type: Some(ChatType::Main),
                    lifecycle: Some(ChatLifecycle::Open),
                    hibernated: Some(false),
                    archived_at_ms: FieldUpdate::Clear,
                    updated_at_ms: Some(now),
                    ..ChatRecordUpdate::default()
                };

                db.update_chat(&chat_id_write, &patch)
            })
            .await?;

        if updated.is_some() {
            self.emit_chat_summary_changed(side_chat_id);
        }

        Ok(updated)
    }

    async fn fork_local_and_emit(
        &self,
        source_chat_id: &ChatId,
        title: Option<String>,
        up_to_turn: Option<u32>,
        target_chat_type: Option<ChatType>,
        copy_transcript: bool,
    ) -> Result<ChatRecord, ChatError> {
        let record = self
            .fork_in_db(
                source_chat_id,
                LocalForkOptions {
                    title,
                    up_to_turn,
                    max_seq_inclusive: None,
                    allow_native_fork: true,
                    target_chat_type,
                    target_provider: None,
                    copy_transcript,
                },
            )
            .await?;

        self.emit_chat_summary_changed(&record.chat_id);

        Ok(record)
    }
}

pub(super) fn resolve_pending_native_fork(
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
            source_provider_type: source.provider_type,
            source_total_items: total_items,
            source_last_item_id: last_id_str,
        });
    }

    let inherited = source.backend_meta.pending_native_fork.as_ref()?;
    let matches = inherited.source_provider_id == source_provider_id
        && inherited.source_provider_type == source.provider_type
        && inherited.source_total_items == total_items
        && inherited.source_last_item_id == last_id_str;

    matches.then(|| inherited.clone())
}

/// Sets or clears a persisted chat's user-authored `custom_title`.
/// Passing `None` or a blank string clears the override and restores the harness auto title.
pub(super) fn rename_chat_in_db(
    db: &mut DbWrite<'_>,
    chat_id: &ChatId,
    custom_title: Option<&str>,
) -> Result<Option<ChatRecord>, StorageError> {
    let normalized = custom_title
        .map(normalize_chat_title)
        .filter(|value| !value.is_empty());
    db.rename_chat(chat_id, normalized.as_deref(), now_ms())
}

struct LocalForkOptions {
    title: Option<String>,
    up_to_turn: Option<u32>,
    max_seq_inclusive: Option<usize>,
    allow_native_fork: bool,
    target_chat_type: Option<ChatType>,
    target_provider: Option<(ProviderId, ProviderType)>,
    copy_transcript: bool,
}

fn fork_local_chat_in_db_with_options(
    db: &mut DbWrite<'_>,
    source_chat_id: &ChatId,
    options: LocalForkOptions,
) -> Result<ChatRecord, ChatError> {
    let source = db
        .read()
        .get_chat(source_chat_id)?
        .ok_or_else(|| ChatError::not_found("Source chat not found"))?;
    let target_chat_kind = options.target_chat_type.unwrap_or(source.chat_type);
    let total_items = db
        .read()
        .load_transcript_page(TranscriptStorageTarget::Main(source_chat_id), None, 1)?
        .total_items;

    let (slice_items, copy_max_seq, is_truncated) = if let Some(max_seq) = options.max_seq_inclusive
    {
        let max_seq_i64 = max_seq as i64;

        let page = db.read().load_transcript_page(
            TranscriptStorageTarget::Main(source_chat_id),
            Some(max_seq_i64.saturating_add(1)),
            MAX_LOADED_TRANSCRIPT_ITEMS,
        )?;

        let truncated = total_items > 0 && max_seq.saturating_add(1) < total_items;
        (page.items, max_seq_i64, truncated)
    } else {
        let slice = db.read().get_transcript_slice(
            source_chat_id,
            &TranscriptSliceFilter {
                max_turn: options.up_to_turn,
                through_item_id: None,
            },
        )?;

        if let Some(turn) = options.up_to_turn
            && slice.items.is_empty()
            && total_items > 0
        {
            return Err(ChatError::not_found(format!(
                "Turn {turn} not found in source chat"
            )));
        }

        let truncated = options.up_to_turn.is_some() && slice.items.len() < total_items;
        (slice.items, slice.max_seq, truncated)
    };

    let forked_from_turn = options
        .up_to_turn
        .or_else(|| slice_items.last().map(TranscriptItem::turn));
    let forked_from_item_id = slice_items.last().map(|item| item.id().clone());
    let source_effective = source.effective_title().to_string();

    let pending_handoff_text = build_fork_handoff_digest(
        &source_effective,
        &slice_items,
        target_chat_kind,
        DEFAULT_HANDOFF_CHAR_BUDGET,
    );

    let backend_meta = ChatBackendMeta {
        pending_native_fork: resolve_pending_native_fork(
            &source,
            total_items,
            forked_from_item_id.as_ref(),
            is_truncated,
            options.allow_native_fork,
        ),
        bot_session: forked_bot_session_meta(source.backend_meta.bot_session.as_ref()),
        ..ChatBackendMeta::default()
    };

    let now = now_ms();
    let chat_id = ChatId::from(Uuid::new_v4().to_string());

    let base_title = if source_effective.is_empty() {
        "New Chat"
    } else {
        source_effective.as_str()
    };

    let resolved_title = match options
        .title
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(title) => title.to_string(),
        None if target_chat_kind == ChatType::Side => String::new(),
        None => match options.up_to_turn {
            Some(turn) if is_truncated => format!("{base_title} (Fork #{turn})"),
            _ => format!("{base_title} (Fork)"),
        },
    };

    let (provider_id, provider_type) = match options.target_provider {
        Some((pid, ptype)) => (Some(pid), ptype),
        None => (source.provider_id, source.provider_type),
    };

    let record = ChatRecord {
        chat_id: chat_id.clone(),
        workspace_id: source.workspace_id,
        provider_id,
        provider_type,
        external_chat_id: ExternalChatId::from(format!("local-{}", chat_id.as_str())),
        cwd: source.cwd,
        title: resolved_title,
        custom_title: None,
        lifecycle: ChatLifecycle::Open,
        hibernated: false,
        pinned: false,
        chat_type: target_chat_kind,
        parent_chat_id: Some(source_chat_id.clone()),
        forked_from_turn,
        forked_from_item_id: forked_from_item_id.clone(),
        pending_handoff_text,
        tab_order: now as i64,
        last_mode_id: source.last_mode_id,
        last_model_id: source.last_model_id,
        last_thought_level: source.last_thought_level,
        usage: None,
        plan: if is_truncated || !options.copy_transcript {
            Vec::new()
        } else {
            source.plan
        },
        backend_meta,
        created_at_ms: now,
        updated_at_ms: now,
        last_activity_at_ms: forked_from_item_id.is_some().then_some(now),
        archived_at_ms: None,
    };

    if options.copy_transcript {
        db.fork_chat_record(&record, source_chat_id, copy_max_seq)?;
    } else {
        db.upsert_chat(&record)?;
    }

    Ok(record)
}
