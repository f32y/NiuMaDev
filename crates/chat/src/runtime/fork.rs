//! Chat forking (native session fork and local transcript handoff fork) and DB rename helpers.

use std::sync::Arc;

use nmd_base::FieldPatch;
use nmd_base::id::{ChatId, ExternalChatId, TranscriptItemId};
use nmd_protocol::bot::BotSessionMeta;
use nmd_protocol::chat::{
    ChatBackendMeta, ChatPhase, PendingNativeFork, TranscriptItem, ViewSlots,
};
use nmd_protocol::workspace::{ChatLifecycle, ChatType};
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::{ChatRecord, ChatRecordPatch, TranscriptSliceFilter};
use nmd_storage::{DbWrite, StorageError};
use tracing::warn;
use uuid::Uuid;

use super::{ChatRuntime, ForkChatRequest, MAX_HYDRATED_TRANSCRIPT_ITEMS};
use crate::active_chat::ActiveChat;
use crate::agent_client::normalize_chat_title;
use crate::error::ChatError;
use crate::handoff::{DEFAULT_HANDOFF_CHAR_BUDGET, build_fork_handoff_digest};
use crate::mcp::BotMcpContext;
use crate::time::now_ms;

fn forked_bot_session_meta(source: Option<&BotSessionMeta>) -> Option<BotSessionMeta> {
    source.map(|meta| BotSessionMeta {
        bot_id: meta.bot_id.clone(),
        mode: meta.mode,
        is_home_chat: false,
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

        if let Some(source_active) = self.get_active_chat(&source_chat_id) {
            if source_active.is_live() && source_active.phase().is_working() {
                return false;
            }

            if source_active.external_chat_id().as_str() != pending.source_external_chat_id {
                return false;
            }

            if source_active.last_item_id().as_deref() != pending.source_last_item_id.as_deref() {
                return false;
            }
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

                let tail = db.get_transcript_tail(&source_chat_id, 1)?;

                if tail.total_items != expected_total {
                    return Ok(false);
                }

                Ok(tail.items.last().map(|item| item.id().as_str()) == expected_last_id.as_deref())
            })
            .await
            .unwrap_or(false)
    }

    pub async fn fork_chat(&self, request: ForkChatRequest) -> Result<Arc<ActiveChat>, ChatError> {
        let mut source_working = false;

        if let Some(source_active) = self.get_active_chat(&request.source_chat_id)
            && source_active.is_live()
        {
            source_working = source_active.phase().is_working();

            source_active.checkpoint_to_storage().await;
        }

        let source_id_read = request.source_chat_id.clone();

        let (source_record, source_total) = self
            .db
            .read(move |db| {
                let Some(record) = db.get_chat(&source_id_read)? else {
                    return Ok(None);
                };

                let tail = db.get_transcript_tail(&source_id_read, 1)?;

                Ok(Some((record, tail.total_items)))
            })
            .await?
            .ok_or_else(|| {
                ChatError::not_found(format!(
                    "Source chat {} not found",
                    request.source_chat_id.as_str()
                ))
            })?;

        let new_chat_id = ChatId::from(Uuid::new_v4().to_string());

        let forked_bot_session =
            forked_bot_session_meta(source_record.backend_meta.bot_session.as_ref());

        let bot_context = forked_bot_session.as_ref().map(BotMcpContext::from);

        let (client, events_rx, init_outcome, additional_dirs, merged_mcp) = self
            .spawn_and_init_chat_client(
                &new_chat_id,
                &source_record.workspace_id,
                &source_record.cwd,
                &request.provider,
                request.allow_html_file_read,
                bot_context,
                request.mcp_servers,
                false,
            )
            .await?;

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
            && source_record.provider_type == request.provider.ty()
            && init_outcome.capabilities.supports_fork;

        let (session_start, used_native_fork) = match if can_try_native_fork {
            match client
                .fork_chat(
                    source_record.external_chat_id.clone(),
                    source_record.cwd.clone(),
                    additional_dirs.clone(),
                    merged_mcp.clone(),
                )
                .await
            {
                Ok(started) => Ok((started, true)),
                Err(error) => {
                    warn!(
                        source_chat_id = request.source_chat_id.as_str(),
                        error = %error,
                        "native fork failed; falling back to fresh session with handoff digest"
                    );

                    client
                        .start_chat(source_record.cwd.clone(), additional_dirs, merged_mcp)
                        .await
                        .map(|fallback| (fallback, false))
                }
            }
        } else {
            client
                .start_chat(source_record.cwd.clone(), additional_dirs, merged_mcp)
                .await
                .map(|started| (started, false))
        } {
            Ok(pair) => pair,
            Err(error) => {
                self.abort_client_setup(&client, &new_chat_id, None).await;

                return Err(error);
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
            provider_type: request.provider.ty(),
            external_chat_id: session_start.external_chat_id,
            cwd: source_record.cwd,
            title: format!("{fork_base} (Fork)"),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            pinned: false,
            chat_type: ChatType::Main,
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
            backend_meta: ChatBackendMeta {
                bot_session: forked_bot_session,
                ..ChatBackendMeta::default()
            },
            created_at_ms: now,
            updated_at_ms: now,
            last_activity_at_ms: (max_seq_i64 >= 0).then_some(now),
            archived_at_ms: None,
        };

        let source_id_write = request.source_chat_id.clone();
        let new_id_write = new_chat_id.clone();

        let fork_result = self
            .db
            .write(move |db| {
                if max_seq_i64 >= 0
                    && let Ok(boundary_page) = db.read().get_transcript_page_before(
                        &source_id_write,
                        max_seq_i64.saturating_add(1),
                        1,
                    )
                    && let Some(last_item) = boundary_page.items.last()
                {
                    fork_record.forked_from_turn = Some(last_item.turn());
                    fork_record.forked_from_item_id = Some(last_item.id().clone());
                }

                db.fork_chat_record(&fork_record, &source_id_write, max_seq_i64)?;

                let page = db
                    .read()
                    .get_transcript_tail(&new_id_write, MAX_HYDRATED_TRANSCRIPT_ITEMS)?;

                Ok((fork_record, page.items))
            })
            .await;

        let (mut fork_record, copied_items) = match fork_result {
            Ok(pair) => pair,
            Err(error) => {
                self.abort_client_setup(&client, &new_chat_id, None).await;

                return Err(ChatError::Storage(error));
            }
        };

        if !used_native_fork {
            let handoff = build_fork_handoff_digest(
                &source_effective,
                &copied_items,
                source_record.chat_type,
                DEFAULT_HANDOFF_CHAR_BUDGET,
            );

            if handoff.is_some() {
                fork_record.pending_handoff_text = handoff.clone();

                let new_id_patch = new_chat_id.clone();
                let now = now_ms();

                let _ = self
                    .db
                    .write(move |db| {
                        let patch = ChatRecordPatch {
                            pending_handoff_text: FieldPatch::from_option(handoff),
                            updated_at_ms: Some(now),
                            ..ChatRecordPatch::default()
                        };

                        db.update_chat(&new_id_patch, &patch)
                    })
                    .await;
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

        Ok(self
            .open_and_register_active_chat(
                new_chat_id,
                fork_record,
                copied_items,
                initial_slots,
                init_outcome.capabilities,
                client,
                events_rx,
                &request.provider,
                self.is_external_sync_monitoring_enabled(),
            )
            .await)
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

    if inherited.source_provider_id == source_provider_id
        && inherited.source_provider_type == source.provider_type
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
    db: &mut DbWrite<'_>,
    chat_id: &ChatId,
    custom_title: Option<&str>,
) -> Result<Option<ChatRecord>, StorageError> {
    let normalized = custom_title
        .map(normalize_chat_title)
        .filter(|value| !value.is_empty());

    db.rename_chat(chat_id, normalized.as_deref(), now_ms())
}

pub(super) struct LocalForkOptions {
    pub title: Option<String>,
    pub up_to_turn: Option<u32>,
    pub allow_native_fork: bool,
    pub target_chat_type: Option<ChatType>,
    pub copy_transcript: bool,
}

/// Duplicates a persisted chat record and its transcript prefix up to an optional `up_to_turn`
/// boundary inside SQLite, attaching both native-fork metadata (when non-truncated) and a bounded
/// context handoff digest fallback for the branched chat.
pub(super) fn fork_local_chat_in_db_with_options(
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
        .get_transcript_tail(source_chat_id, 1)?
        .total_items;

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

    let is_truncated = options.up_to_turn.is_some() && slice.items.len() < total_items;

    let forked_from_turn = options
        .up_to_turn
        .or_else(|| slice.items.last().map(TranscriptItem::turn));

    let forked_from_item_id = slice.items.last().map(|item| item.id().clone());

    let source_effective = source.effective_title().to_string();

    let pending_handoff_text = build_fork_handoff_digest(
        &source_effective,
        &slice.items,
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

    let explicit_title = options
        .title
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    let resolved_title = match explicit_title {
        Some(title) => title,
        None if target_chat_kind == ChatType::Side => String::new(),
        None => match options.up_to_turn {
            Some(turn) if is_truncated => format!("{base_title} (Fork #{turn})"),
            _ => format!("{base_title} (Fork)"),
        },
    };

    let has_forked_items = forked_from_item_id.is_some();

    let record = ChatRecord {
        chat_id: chat_id.clone(),
        workspace_id: source.workspace_id,
        provider_id: source.provider_id,
        provider_type: source.provider_type,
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
        forked_from_item_id,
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
        last_activity_at_ms: has_forked_items.then_some(now),
        archived_at_ms: None,
    };

    if options.copy_transcript {
        db.fork_chat_record(&record, source_chat_id, slice.max_seq)?;
    } else {
        db.upsert_chat(&record)?;
    }

    Ok(record)
}
