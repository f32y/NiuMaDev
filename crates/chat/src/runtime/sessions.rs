//! Chat session creation, resume, attachment, MCP launch wiring, and per-chat lifecycle locks.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use nmd_base::error::DomainErrorCode;
use nmd_base::id::{BotId, ChatId, ExternalChatId, ProviderId, WorkspaceId};
use nmd_protocol::bot::BotSessionMode;
use nmd_protocol::chat::{
    ChatBackendMeta, ChatPatch, ChatPhase, ChatSnapshot, TranscriptItem, ViewSlots,
};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::{ChatLifecycle, ChatType, ExternalChatSyncState, WorkspaceType};
use nmd_storage::CoalesceKey;
use nmd_storage::mcp::McpServerConfig;
use nmd_storage::provider::{ProviderConfig, ProviderOptions};
use nmd_storage::records::{ChatDeleteOptions, ChatRecord, ChatRecordPatch};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, broadcast, mpsc};
use tracing::warn;
use uuid::Uuid;

use super::{ChatRuntime, CreateChatRequest, MAX_HYDRATED_TRANSCRIPT_ITEMS, ResumeChatRequest};
use crate::active_chat::{ActiveChat, ActiveChatInit};
use crate::agent_client::{
    ClientCapabilities, ClientEvent, InitializeOutcome, ProviderTelemetryHandle, SharedAgentClient,
    build_workspace_roots, normalize_chat_title, sanitize_additional_dirs,
};
use crate::client_factory::{
    ClientSpawnRequest, provider_auto_allow_mcp_in_auto_mode, resolve_provider_debug_log_path,
};
use crate::diff_builder::ensure_items_diffs_precomputed;
use crate::error::ChatError;
use crate::external_sessions::{inspect_chat_external_sync, resolve_resume_cwd};
use crate::handoff::{DEFAULT_HANDOFF_CHAR_BUDGET, build_fork_handoff_digest};
use crate::host_events::HostEvent;
use crate::mcp::{BotMcpContext, BuiltinMcpGrant, HTML_RENDER_MCP_SERVER_NAME};
use crate::provider_ops::provider_has_custom_endpoint;
use crate::time::now_ms;

pub(super) struct ChatLifecycleState {
    pub(super) lock: Arc<AsyncMutex<()>>,
    pub(super) epoch: u64,
    pub(super) pending_hibernate_epoch: Option<u64>,
}

pub(super) struct ChatLifecycleGuard<'a> {
    runtime: &'a ChatRuntime,
    chat_id: ChatId,
    pub(super) lock: Arc<AsyncMutex<()>>,
    _guard: Option<OwnedMutexGuard<()>>,
}

impl Drop for ChatLifecycleGuard<'_> {
    fn drop(&mut self) {
        let _ = self._guard.take();
        self.runtime
            .prune_unused_lifecycle_state(&self.chat_id, &self.lock);
    }
}

impl ChatRuntime {
    pub(super) fn resolve_debug_log_path(&self, provider: &ProviderConfig) -> Option<PathBuf> {
        resolve_provider_debug_log_path(self.debug_log_dir.as_deref(), provider, now_ms())
    }

    pub(super) async fn resolve_workspace_session_context(
        &self,
        workspace_id: &WorkspaceId,
        cwd: &str,
    ) -> Result<(Vec<String>, Option<BotId>), ChatError> {
        let ws_id = workspace_id.clone();

        let Some(workspace) = self.db.read(move |db| db.get_workspace(&ws_id)).await? else {
            return Ok((Vec::new(), None));
        };

        let additional_dirs = sanitize_additional_dirs(cwd, &workspace.additional_dirs);
        let bot_id = (workspace.workspace_type == WorkspaceType::BotHome)
            .then_some(workspace.bot_id)
            .flatten();

        Ok((additional_dirs, bot_id))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn prepare_chat_mcp_servers(
        &self,
        provider: &ProviderConfig,
        chat_id: &ChatId,
        cwd: &str,
        additional_dirs: &[String],
        allow_html_file_read: bool,
        bot_context: Option<BotMcpContext>,
        user_servers: Vec<McpServerConfig>,
    ) -> Result<Vec<McpServerConfig>, ChatError> {
        let mut resolved_user_servers = Vec::with_capacity(user_servers.len());
        let cwd_path = (!cwd.trim().is_empty()).then(|| PathBuf::from(cwd));

        for server in user_servers {
            if !server.enabled {
                continue;
            }

            if server.transport.is_managed_or_shared() {
                self.ensure_shared_mcp_actor_started();

                match self
                    .shared_mcp_service
                    .ensure_for_chat(chat_id.clone(), server.clone(), cwd_path.clone())
                    .await
                {
                    Ok(resolved) => resolved_user_servers.push(resolved),
                    Err(error) => {
                        tracing::warn!(
                            chat_id = chat_id.as_str(),
                            server_id = server.id.as_str(),
                            server_name = %server.name,
                            %error,
                            "failed to start shared/managed MCP server; skipping for this session"
                        );
                    }
                }
            } else {
                resolved_user_servers.push(server);
            }
        }

        let has_builtin_collision = resolved_user_servers.iter().any(|srv| {
            srv.name
                .trim()
                .eq_ignore_ascii_case(HTML_RENDER_MCP_SERVER_NAME)
        });

        if has_builtin_collision {
            return Ok(resolved_user_servers);
        }

        let mcp_server = self.ensure_mcp_server().await?;
        let workspace_roots: Vec<PathBuf> = build_workspace_roots(cwd, additional_dirs)
            .into_iter()
            .map(PathBuf::from)
            .collect();

        let grant = BuiltinMcpGrant {
            chat_id: chat_id.clone(),
            workspace_roots,
            allow_file_read: allow_html_file_read,
            bot_context,
        };

        // DSH mounts MCP servers once when launching its shared web server, so concurrent chats
        // sharing the same workspace reuse one scoped token to keep process pooling intact.
        let endpoint = if matches!(provider.options, ProviderOptions::Dsh(_)) {
            let roots_key = build_workspace_roots(cwd, additional_dirs).join("\0");

            let scope_key = match &grant.bot_context {
                Some(ctx) => format!(
                    "dsh:{roots_key}:file_read={allow_html_file_read}:bot={}:mode={}",
                    ctx.bot_id.as_str(),
                    ctx.mode.as_str()
                ),
                None => format!("dsh:{roots_key}:file_read={allow_html_file_read}"),
            };

            mcp_server.issue_shared_grant(&scope_key, grant)?
        } else {
            mcp_server.issue_grant(grant)?
        };

        let mut merged = Vec::with_capacity(resolved_user_servers.len() + 1);
        merged.push(endpoint.to_http_server_config());
        merged.extend(resolved_user_servers);

        Ok(merged)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn spawn_and_init_chat_client(
        &self,
        chat_id: &ChatId,
        workspace_id: &WorkspaceId,
        cwd: &str,
        provider: &ProviderConfig,
        allow_html_file_read: bool,
        bot_context: Option<BotMcpContext>,
        mcp_servers: Vec<McpServerConfig>,
        record_resume_auth: bool,
    ) -> Result<
        (
            SharedAgentClient,
            mpsc::UnboundedReceiver<ClientEvent>,
            InitializeOutcome,
            Vec<String>,
            Vec<McpServerConfig>,
        ),
        ChatError,
    > {
        let (env_overrides, unset_env) = self.resolve_provider_env(provider).await?;
        let (additional_dirs, workspace_bot_id) = self
            .resolve_workspace_session_context(workspace_id, cwd)
            .await?;

        let effective_bot_context = bot_context.or_else(|| {
            workspace_bot_id.map(|bot_id| BotMcpContext {
                bot_id,
                mode: BotSessionMode::Normal,
            })
        });

        let merged_mcp = self
            .prepare_chat_mcp_servers(
                provider,
                chat_id,
                cwd,
                &additional_dirs,
                allow_html_file_read,
                effective_bot_context,
                mcp_servers,
            )
            .await?;

        let debug_log_path = self.resolve_debug_log_path(provider);

        let discovered_models =
            if provider.ty() == ProviderType::Dsh && provider_has_custom_endpoint(provider) {
                self.load_provider_discovered_models(&provider.id).await
            } else {
                Vec::new()
            };

        let (client, events_rx) = match self
            .client_factory
            .spawn_client(ClientSpawnRequest {
                provider: provider.clone(),
                cwd: PathBuf::from(cwd),
                additional_dirs: additional_dirs.clone(),
                env_overrides,
                unset_env,
                mcp_servers: merged_mcp.clone(),
                mcp_bridge_binary: self.resolved_mcp_bridge_binary(),
                debug_log_path,
                discovered_models,
                telemetry: Some(ProviderTelemetryHandle::new(
                    provider.id.clone(),
                    Arc::new(self.quota_service.clone()),
                )),
            })
            .await
        {
            Ok(pair) => pair,
            Err(error) => {
                self.revoke_mcp_chat(chat_id);
                if record_resume_auth {
                    self.record_resume_auth_failure(chat_id, &error);
                }
                return Err(error);
            }
        };

        let init_outcome = match client.initialize().await {
            Ok(outcome) => outcome,
            Err(error) => {
                self.abort_client_setup(&client, chat_id, record_resume_auth.then_some(&error))
                    .await;
                return Err(error);
            }
        };

        Ok((client, events_rx, init_outcome, additional_dirs, merged_mcp))
    }

    pub(super) async fn abort_client_setup(
        &self,
        client: &SharedAgentClient,
        chat_id: &ChatId,
        resume_auth_error: Option<&ChatError>,
    ) {
        client.close().await;
        self.revoke_mcp_chat(chat_id);
        if let Some(error) = resume_auth_error {
            self.record_resume_auth_failure(chat_id, error);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn open_and_register_active_chat(
        &self,
        chat_id: ChatId,
        record: ChatRecord,
        initial_items: Vec<TranscriptItem>,
        initial_slots: ViewSlots,
        capabilities: ClientCapabilities,
        client: SharedAgentClient,
        events_rx: mpsc::UnboundedReceiver<ClientEvent>,
        provider: &ProviderConfig,
        monitoring_enabled: bool,
    ) -> Arc<ActiveChat> {
        let prompt_injector = self.prompt_injector.read().clone();

        let active = ActiveChat::open(ActiveChatInit {
            record,
            initial_items,
            initial_slots,
            capabilities,
            client: Some(client),
            events_rx: Some(events_rx),
            publisher_config: self.publisher_config(),
            db: self.db.clone(),
            blobs: Arc::clone(&self.blobs),
            thought_level_memory: Some(Arc::clone(&self.thought_level_memory)),
            mcp_approvals: Some(Arc::clone(&self.mcp_approvals)),
            auto_allow_mcp_in_auto_mode: provider_auto_allow_mcp_in_auto_mode(provider),
            prompt_injector,
        })
        .await;
        active.set_external_sync_monitoring_enabled(monitoring_enabled);

        self.register_active_chat(chat_id, Arc::clone(&active));

        active
    }

    pub async fn create_chat(
        &self,
        request: CreateChatRequest,
    ) -> Result<Arc<ActiveChat>, ChatError> {
        let chat_id = ChatId::from(Uuid::new_v4().to_string());
        let bot_context = request.bot_session.as_ref().map(BotMcpContext::from);

        let (client, events_rx, init_outcome, additional_dirs, merged_mcp) = self
            .spawn_and_init_chat_client(
                &chat_id,
                &request.workspace_id,
                &request.cwd,
                &request.provider,
                request.allow_html_file_read,
                bot_context,
                request.mcp_servers,
                false,
            )
            .await?;

        let session_start = match client
            .start_chat(request.cwd.clone(), additional_dirs, merged_mcp)
            .await
        {
            Ok(started) => started,
            Err(error) => {
                self.abort_client_setup(&client, &chat_id, None).await;
                return Err(error);
            }
        };

        let now = now_ms();

        let title = request
            .title
            .as_deref()
            .map(normalize_chat_title)
            .unwrap_or_default();

        let record = ChatRecord {
            chat_id: chat_id.clone(),
            workspace_id: request.workspace_id,
            provider_id: Some(request.provider.id.clone()),
            provider_type: request.provider.ty(),
            external_chat_id: session_start.external_chat_id,
            cwd: request.cwd,
            title: title.clone(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            pinned: false,
            chat_type: ChatType::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            pending_handoff_text: None,
            tab_order: 0,
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta {
                bot_session: request.bot_session,
                ..ChatBackendMeta::default()
            },
            created_at_ms: now,
            updated_at_ms: now,
            last_activity_at_ms: None,
            archived_at_ms: None,
        };
        let record_for_write = record.clone();
        let upsert_result = self
            .db
            .write(move |db| db.upsert_chat(&record_for_write))
            .await;

        if let Err(error) = upsert_result {
            self.abort_client_setup(&client, &chat_id, None).await;
            return Err(ChatError::Storage(error));
        }

        self.cache_discovered_models_from_slots(&request.provider, &session_start.config_options);

        let initial_slots = ViewSlots {
            phase: ChatPhase::Ready,
            title,
            config_options: session_start.config_options,
            commands: session_start.commands,
            supports_images: Some(init_outcome.capabilities.supports_images),
            steering_mode: init_outcome.capabilities.steering_mode,
            ..ViewSlots::default()
        };

        Ok(self
            .open_and_register_active_chat(
                chat_id,
                record,
                Vec::new(),
                initial_slots,
                init_outcome.capabilities,
                client,
                events_rx,
                &request.provider,
                self.is_external_sync_monitoring_enabled(),
            )
            .await)
    }

    pub async fn resume_chat(
        &self,
        request: ResumeChatRequest,
    ) -> Result<Arc<ActiveChat>, ChatError> {
        let _lifecycle = self.lock_chat_lifecycle(&request.chat_id).await;
        self.resume_chat_locked(request).await
    }

    pub(super) async fn resume_chat_locked(
        &self,
        request: ResumeChatRequest,
    ) -> Result<Arc<ActiveChat>, ChatError> {
        if let Some(existing) = self.get_active_chat(&request.chat_id)
            && existing.is_live()
        {
            return Ok(existing);
        }

        let req_chat_id = request.chat_id.clone();

        let (record, persisted_items) = self
            .db
            .read(move |db| {
                let Some(record) = db.get_chat(&req_chat_id)? else {
                    return Ok(None);
                };

                let mut page =
                    db.get_transcript_tail(&req_chat_id, MAX_HYDRATED_TRANSCRIPT_ITEMS)?;
                ensure_items_diffs_precomputed(&mut page.items);

                Ok(Some((record, page.items)))
            })
            .await?
            .ok_or_else(|| {
                ChatError::not_found(format!("Chat {} not found", request.chat_id.as_str()))
            })?;

        let bot_context = request.bot_context.or_else(|| {
            record
                .backend_meta
                .bot_session
                .as_ref()
                .map(BotMcpContext::from)
        });

        let (client, events_rx, init_outcome, additional_dirs, merged_mcp) = self
            .spawn_and_init_chat_client(
                &request.chat_id,
                &record.workspace_id,
                &record.cwd,
                &request.provider,
                request.allow_html_file_read,
                bot_context,
                request.mcp_servers,
                true,
            )
            .await?;

        let is_local_placeholder = record.external_chat_id.as_str().starts_with("local-");
        let monitoring_enabled = self.is_external_sync_monitoring_enabled();
        let has_external_import = record.backend_meta.external_import.is_some();
        let external_was_up_to_date = monitoring_enabled
            && has_external_import
            && inspect_chat_external_sync(&record, now_ms()).status
                != ExternalChatSyncState::Modified;
        let allow_watermark_sync =
            !monitoring_enabled || !has_external_import || external_was_up_to_date;

        let native_fork_source_id =
            if is_local_placeholder && init_outcome.capabilities.supports_fork {
                match record.backend_meta.pending_native_fork.as_ref() {
                    Some(pending)
                        if self
                            .is_pending_native_fork_eligible(pending, &request.provider)
                            .await =>
                    {
                        Some(ExternalChatId::from(
                            pending.source_external_chat_id.clone(),
                        ))
                    }
                    _ => None,
                }
            } else {
                None
            };

        let (session_start, used_native_fork, imported_handoff_fallback) = if is_local_placeholder {
            if let Some(source_external_id) = native_fork_source_id {
                match client
                    .fork_chat(
                        source_external_id,
                        record.cwd.clone(),
                        additional_dirs.clone(),
                        merged_mcp.clone(),
                    )
                    .await
                {
                    Ok(started) => (started, true, None),
                    Err(error) if error.code() == DomainErrorCode::AuthRequired => {
                        self.abort_client_setup(&client, &request.chat_id, Some(&error))
                            .await;
                        return Err(error);
                    }
                    Err(error) => {
                        warn!(
                            chat_id = request.chat_id.as_str(),
                            error = %error,
                            "native fork failed during resume; falling back to fresh session with handoff digest"
                        );

                        match client
                            .start_chat(record.cwd.clone(), additional_dirs, merged_mcp)
                            .await
                        {
                            Ok(fallback) => (fallback, false, None),
                            Err(start_error) => {
                                self.abort_client_setup(
                                    &client,
                                    &request.chat_id,
                                    Some(&start_error),
                                )
                                .await;

                                return Err(start_error);
                            }
                        }
                    }
                }
            } else {
                match client
                    .start_chat(record.cwd.clone(), additional_dirs, merged_mcp)
                    .await
                {
                    Ok(started) => (started, false, None),
                    Err(error) => {
                        self.abort_client_setup(&client, &request.chat_id, Some(&error))
                            .await;
                        return Err(error);
                    }
                }
            }
        } else {
            let resume_cwd = resolve_resume_cwd(&record);

            let resume_attempt = if init_outcome.capabilities.supports_resume {
                client
                    .resume_chat(
                        record.external_chat_id.clone(),
                        resume_cwd,
                        additional_dirs.clone(),
                        merged_mcp.clone(),
                    )
                    .await
            } else if init_outcome.capabilities.supports_load {
                client
                    .load_chat(
                        record.external_chat_id.clone(),
                        resume_cwd,
                        additional_dirs.clone(),
                        merged_mcp.clone(),
                    )
                    .await
            } else {
                client
                    .start_chat(
                        record.cwd.clone(),
                        additional_dirs.clone(),
                        merged_mcp.clone(),
                    )
                    .await
            };

            let (started, fallback_handoff) = match resume_attempt {
                Ok(started) => (started, None),
                Err(error) if error.code() == DomainErrorCode::AuthRequired => {
                    self.abort_client_setup(&client, &request.chat_id, Some(&error))
                        .await;
                    return Err(error);
                }
                Err(error) => {
                    warn!(
                        chat_id = request.chat_id.as_str(),
                        error = %error,
                        "native session resume failed; starting fresh session"
                    );

                    let fallback = match client
                        .start_chat(record.cwd.clone(), additional_dirs, merged_mcp)
                        .await
                    {
                        Ok(fallback) => fallback,
                        Err(start_error) => {
                            self.abort_client_setup(&client, &request.chat_id, Some(&start_error))
                                .await;
                            return Err(start_error);
                        }
                    };

                    let handoff = if record.backend_meta.external_import.is_some()
                        && !persisted_items.is_empty()
                    {
                        build_fork_handoff_digest(
                            record.effective_title(),
                            &persisted_items,
                            record.chat_type,
                            DEFAULT_HANDOFF_CHAR_BUDGET,
                        )
                    } else {
                        None
                    };

                    (fallback, handoff)
                }
            };

            (started, false, fallback_handoff)
        };

        let req_chat_id = request.chat_id.clone();
        let next_ext_id = session_start.external_chat_id.clone();
        let fallback_for_write = imported_handoff_fallback.clone();

        let updated_record = self
            .db
            .write(move |db| match db.read().get_chat(&req_chat_id)? {
                Some(mut latest) => {
                    let mut dirty = false;

                    if next_ext_id != latest.external_chat_id {
                        latest.external_chat_id = next_ext_id;
                        latest.lifecycle = ChatLifecycle::Open;
                        dirty = true;
                    }

                    if latest.hibernated {
                        latest.hibernated = false;
                        dirty = true;
                    }
                    if latest.backend_meta.pending_native_fork.take().is_some() {
                        dirty = true;
                    }
                    if used_native_fork && latest.pending_handoff_text.take().is_some() {
                        dirty = true;
                    }
                    if let Some(ref digest) = fallback_for_write {
                        latest.pending_handoff_text = Some(digest.clone());
                        dirty = true;
                    }
                    if dirty {
                        latest.updated_at_ms = now_ms();
                        let _ = db.upsert_chat(&latest);
                    }

                    Ok(Some(latest))
                }
                None => Ok(None),
            })
            .await?;

        let Some(updated_record) = updated_record else {
            client.close().await;
            self.revoke_mcp_chat(&request.chat_id);
            return Err(ChatError::not_found(format!(
                "Chat {} not found",
                request.chat_id.as_str()
            )));
        };

        self.cache_discovered_models_from_slots(&request.provider, &session_start.config_options);

        if let Some(dormant) = self.get_active_chat(&request.chat_id) {
            let handle = self.resolve_tokio_handle();
            dormant.set_tokio_handle(handle.clone());
            self.ensure_chat_event_observer(&dormant, handle);

            dormant.sync_provider(
                request.provider.id.clone(),
                request.provider.ty(),
                Some(Arc::clone(&self.thought_level_memory)),
            );

            if used_native_fork {
                dormant.clear_pending_handoff();
            } else if let Some(digest) = imported_handoff_fallback {
                dormant.set_pending_handoff(Some(digest));
            }

            dormant.set_external_sync_monitoring_enabled(monitoring_enabled);
            dormant.set_allow_local_external_watermark_sync(allow_watermark_sync);
            dormant.set_auto_allow_mcp_in_auto_mode(provider_auto_allow_mcp_in_auto_mode(
                &request.provider,
            ));

            dormant.attach_client(
                session_start.external_chat_id,
                init_outcome.capabilities,
                client,
                events_rx,
            );

            dormant.apply_session_start_slots(session_start.config_options, session_start.commands);

            if external_was_up_to_date {
                dormant.record_local_external_write_and_followup(true).await;
            }

            return Ok(dormant);
        }

        let initial_slots = ViewSlots {
            phase: ChatPhase::Ready,
            title: updated_record.effective_title().to_string(),
            config_options: session_start.config_options,
            commands: session_start.commands,
            plan: updated_record.plan.clone(),
            usage: updated_record.usage,
            supports_images: Some(init_outcome.capabilities.supports_images),
            steering_mode: init_outcome.capabilities.steering_mode,
            ..ViewSlots::default()
        };

        let active = self
            .open_and_register_active_chat(
                request.chat_id,
                updated_record,
                persisted_items,
                initial_slots,
                init_outcome.capabilities,
                client,
                events_rx,
                &request.provider,
                monitoring_enabled,
            )
            .await;
        active.set_allow_local_external_watermark_sync(allow_watermark_sync);

        if external_was_up_to_date {
            active.record_local_external_write_and_followup(true).await;
        }

        Ok(active)
    }

    /// Synchronously registers an empty dormant `ActiveChat` for a newly created local chat so
    /// immediate UI attachment hits the O(1) in-memory fast path without a SQLite roundtrip.
    pub fn register_new_local_chat(
        &self,
        record: ChatRecord,
        provider: &ProviderConfig,
    ) -> Arc<ActiveChat> {
        let chat_id = record.chat_id.clone();

        let initial_slots = ViewSlots {
            phase: ChatPhase::Idle,
            title: record.effective_title().to_string(),
            plan: record.plan.clone(),
            usage: record.usage,
            ..ViewSlots::default()
        };

        let dormant = ActiveChat::open_empty(ActiveChatInit {
            record,
            initial_items: Vec::new(),
            initial_slots,
            capabilities: ClientCapabilities::default(),
            client: None,
            events_rx: None,
            publisher_config: self.publisher_config(),
            db: self.db.clone(),
            blobs: Arc::clone(&self.blobs),
            thought_level_memory: Some(Arc::clone(&self.thought_level_memory)),
            mcp_approvals: Some(Arc::clone(&self.mcp_approvals)),
            auto_allow_mcp_in_auto_mode: provider_auto_allow_mcp_in_auto_mode(provider),
            prompt_injector: self.prompt_injector.read().clone(),
        });

        let handle = self.resolve_tokio_handle();
        dormant.set_tokio_handle(handle.clone());
        dormant.set_external_sync_monitoring_enabled(self.is_external_sync_monitoring_enabled());

        let (registered, was_inserted) = {
            let mut chats = self.active_chats.lock();

            if let Some(existing) = chats.get(&chat_id) {
                (Arc::clone(existing), false)
            } else {
                chats.insert(chat_id.clone(), Arc::clone(&dormant));
                (dormant, true)
            }
        };

        if was_inserted {
            self.ensure_chat_event_observer(&registered, handle);
        }

        registered
    }

    pub async fn attach_chat(
        &self,
        chat_id: &ChatId,
        page_size: Option<usize>,
    ) -> Result<(ChatSnapshot, broadcast::Receiver<ChatPatch>), ChatError> {
        if let Some(active) = self.get_active_chat(chat_id) {
            return Ok(active.attach(page_size));
        }

        let chat_id_read = chat_id.clone();

        let (record, persisted_items, auto_allow_mcp_in_auto_mode) = self
            .db
            .read(move |db| {
                let Some(record) = db.get_chat(&chat_id_read)? else {
                    return Ok(None);
                };

                let mut page =
                    db.get_transcript_tail(&chat_id_read, MAX_HYDRATED_TRANSCRIPT_ITEMS)?;
                ensure_items_diffs_precomputed(&mut page.items);
                let resolved_provider_id = record
                    .provider_id
                    .clone()
                    .unwrap_or_else(|| ProviderId::from(record.provider_type.as_str()));

                let auto_allow_mcp = db
                    .get_provider(&resolved_provider_id)
                    .ok()
                    .flatten()
                    .is_some_and(|provider| provider_auto_allow_mcp_in_auto_mode(&provider));

                Ok(Some((record, page.items, auto_allow_mcp)))
            })
            .await?
            .ok_or_else(|| ChatError::not_found(format!("Chat {} not found", chat_id.as_str())))?;

        let initial_slots = ViewSlots {
            phase: ChatPhase::Idle,
            title: record.effective_title().to_string(),
            plan: record.plan.clone(),
            usage: record.usage,
            ..ViewSlots::default()
        };

        let prompt_injector = self.prompt_injector.read().clone();

        let dormant = ActiveChat::open(ActiveChatInit {
            record,
            initial_items: persisted_items,
            initial_slots,
            capabilities: ClientCapabilities::default(),
            client: None,
            events_rx: None,
            publisher_config: self.publisher_config(),
            db: self.db.clone(),
            blobs: Arc::clone(&self.blobs),
            thought_level_memory: Some(Arc::clone(&self.thought_level_memory)),
            mcp_approvals: Some(Arc::clone(&self.mcp_approvals)),
            auto_allow_mcp_in_auto_mode,
            prompt_injector,
        })
        .await;

        dormant.set_tokio_handle(self.resolve_tokio_handle());
        dormant.set_external_sync_monitoring_enabled(self.is_external_sync_monitoring_enabled());

        let (registered, was_inserted) = {
            let mut chats = self.active_chats.lock();

            if let Some(existing) = chats.get(chat_id) {
                (Arc::clone(existing), false)
            } else {
                chats.insert(chat_id.clone(), Arc::clone(&dormant));
                (dormant, true)
            }
        };

        if was_inserted {
            self.ensure_chat_event_observer(&registered, None);
            self.host_events.emit(HostEvent::ChatSummaryChanged {
                chat_id: chat_id.clone(),
            });
        }

        Ok(registered.attach(page_size))
    }

    pub(super) fn chat_lifecycle_lock(&self, chat_id: &ChatId) -> Arc<AsyncMutex<()>> {
        let mut states = self.chat_lifecycle_states.lock();

        Arc::clone(
            &states
                .entry(chat_id.clone())
                .or_insert_with(|| ChatLifecycleState {
                    lock: Arc::new(AsyncMutex::new(())),
                    epoch: 0,
                    pending_hibernate_epoch: None,
                })
                .lock,
        )
    }

    pub(super) async fn lock_chat_lifecycle(&self, chat_id: &ChatId) -> ChatLifecycleGuard<'_> {
        let lock = self.chat_lifecycle_lock(chat_id);
        let guard = Arc::clone(&lock).lock_owned().await;

        ChatLifecycleGuard {
            runtime: self,
            chat_id: chat_id.clone(),
            lock,
            _guard: Some(guard),
        }
    }

    pub(super) fn bump_chat_lifecycle_epoch(
        &self,
        chat_id: &ChatId,
        pending_hibernate: bool,
    ) -> u64 {
        let next_epoch = self.next_lifecycle_epoch.fetch_add(1, Ordering::AcqRel);
        let mut states = self.chat_lifecycle_states.lock();

        let state = states
            .entry(chat_id.clone())
            .or_insert_with(|| ChatLifecycleState {
                lock: Arc::new(AsyncMutex::new(())),
                epoch: 0,
                pending_hibernate_epoch: None,
            });
        state.epoch = next_epoch;
        state.pending_hibernate_epoch = pending_hibernate.then_some(next_epoch);

        next_epoch
    }

    pub(super) fn consume_pending_hibernate_epoch(
        &self,
        chat_id: &ChatId,
        expected_epoch: u64,
    ) -> bool {
        let mut states = self.chat_lifecycle_states.lock();

        let Some(state) = states.get_mut(chat_id) else {
            return false;
        };
        if state.epoch != expected_epoch {
            return false;
        }
        if state.pending_hibernate_epoch == Some(expected_epoch) {
            state.pending_hibernate_epoch = None;
        }

        true
    }

    pub(super) fn prune_unused_lifecycle_state(
        &self,
        chat_id: &ChatId,
        held_lock: &Arc<AsyncMutex<()>>,
    ) {
        let mut states = self.chat_lifecycle_states.lock();

        let should_remove = states.get(chat_id).is_some_and(|state| {
            Arc::ptr_eq(&state.lock, held_lock)
                && Arc::strong_count(&state.lock) == 2
                && state.pending_hibernate_epoch.is_none()
        });

        if should_remove {
            states.remove(chat_id);
        }
    }

    /// Synchronously records hibernation intent via coalesced write and returns an epoch token for
    /// [`Self::finish_hibernate_chat`], preventing out-of-order teardown if the user resumes
    /// before the async hibernation task starts.
    pub fn begin_hibernate_chat(&self, chat_id: &ChatId) -> u64 {
        let epoch = self.bump_chat_lifecycle_epoch(chat_id, true);
        let chat_id_write = chat_id.clone();
        let host_events = self.host_events.clone();

        self.db
            .write_coalesced(CoalesceKey::ChatHibernated(chat_id.clone()), move |db| {
                if db
                    .update_chat(
                        &chat_id_write,
                        &ChatRecordPatch {
                            hibernated: Some(true),
                            ..ChatRecordPatch::default()
                        },
                    )?
                    .is_some()
                {
                    host_events.emit(HostEvent::ChatSummaryChanged {
                        chat_id: chat_id_write,
                    });
                }

                Ok(())
            });

        epoch
    }

    /// Synchronously clears the persisted hibernation flag via coalesced write and advances the
    /// lifecycle epoch so any queued hibernation teardown for an older epoch becomes a no-op.
    pub fn begin_resume_chat(&self, chat_id: &ChatId) -> u64 {
        let epoch = self.bump_chat_lifecycle_epoch(chat_id, false);
        let chat_id_write = chat_id.clone();
        let host_events = self.host_events.clone();

        self.db
            .write_coalesced(CoalesceKey::ChatHibernated(chat_id.clone()), move |db| {
                if db
                    .update_chat(
                        &chat_id_write,
                        &ChatRecordPatch {
                            hibernated: Some(false),
                            ..ChatRecordPatch::default()
                        },
                    )?
                    .is_some()
                {
                    host_events.emit(HostEvent::ChatSummaryChanged {
                        chat_id: chat_id_write,
                    });
                }

                Ok(())
            });

        epoch
    }

    /// Completes async hibernation teardown for `expected_epoch`: revokes MCP access, stops the
    /// agent process, checkpoints SQLite state, and evicts the `ActiveChat` from memory.
    pub async fn finish_hibernate_chat(&self, chat_id: &ChatId, expected_epoch: u64) {
        let _lifecycle = self.lock_chat_lifecycle(chat_id).await;

        if !self.consume_pending_hibernate_epoch(chat_id, expected_epoch) {
            return;
        }

        self.revoke_mcp_chat(chat_id);

        if let Some(active) = self.get_active_chat(chat_id) {
            active.hibernate().await;
            let mut chats = self.active_chats.lock();

            if chats
                .get(chat_id)
                .is_some_and(|existing| Arc::ptr_eq(existing, &active))
            {
                chats.remove(chat_id);
            }
        }

        let _ = self.db.flush().await;
    }

    pub async fn hibernate_chat(&self, chat_id: &ChatId) {
        let epoch = self.begin_hibernate_chat(chat_id);
        self.finish_hibernate_chat(chat_id, epoch).await;
    }

    /// Tears down any stale client process and attaches a fresh one with current provider config.
    pub async fn reconnect_chat(
        &self,
        request: ResumeChatRequest,
    ) -> Result<Arc<ActiveChat>, ChatError> {
        let chat_id = request.chat_id.clone();
        let provider_id = request.provider.id.clone();
        let _lifecycle = self.lock_chat_lifecycle(&chat_id).await;
        self.revoke_mcp_chat(&chat_id);

        if let Some(active) = self.get_active_chat(&chat_id) {
            active.prepare_reconnect().await;
        }

        let has_other_live_provider_chat = {
            let chats = self.active_chats.lock();
            chats.iter().any(|(id, chat)| {
                id != &chat_id && chat.is_live() && chat.provider_id() == provider_id
            })
        };

        if !has_other_live_provider_chat {
            self.client_factory
                .invalidate_provider_pools(Some(&provider_id))
                .await;
        }

        match self.resume_chat_locked(request).await {
            Ok(active) => Ok(active),
            Err(error) => {
                if let Some(active) = self.get_active_chat(&chat_id) {
                    if error.code() == DomainErrorCode::AuthRequired {
                        active.mark_auth_required(error.user_message());
                    } else {
                        active.mark_error(error.user_message());
                    }
                }

                Err(error)
            }
        }
    }

    pub(super) fn record_resume_auth_failure(&self, chat_id: &ChatId, error: &ChatError) {
        if error.code() == DomainErrorCode::AuthRequired
            && let Some(active) = self.get_active_chat(chat_id)
        {
            active.mark_auth_required(error.user_message());
        }
    }

    pub async fn close_chat(&self, chat_id: &ChatId) {
        let _lifecycle = self.lock_chat_lifecycle(chat_id).await;
        self.close_chat_locked(chat_id, true).await;
        let chat_id_write = chat_id.clone();
        let now = now_ms();
        let _ = self
            .db
            .write(move |db| db.close_chat_tab(&chat_id_write, now))
            .await;
        self.host_events.emit(HostEvent::ChatSummaryChanged {
            chat_id: chat_id.clone(),
        });
    }

    pub async fn close_chat_without_db(&self, chat_id: &ChatId, persist_checkpoint: bool) {
        let _lifecycle = self.lock_chat_lifecycle(chat_id).await;
        self.close_chat_locked(chat_id, persist_checkpoint).await;
    }

    pub(super) async fn close_chat_locked(&self, chat_id: &ChatId, persist_checkpoint: bool) {
        self.bump_chat_lifecycle_epoch(chat_id, false);
        self.revoke_mcp_chat(chat_id);
        let removed = self.active_chats.lock().remove(chat_id);

        if let Some(active) = removed {
            if persist_checkpoint {
                active.close().await;
            } else {
                active.close_without_checkpoint().await;
            }
        }
    }

    pub async fn archive_chat(&self, chat_id: &ChatId) {
        let _lifecycle = self.lock_chat_lifecycle(chat_id).await;
        self.close_chat_locked(chat_id, true).await;

        let chat_id_write = chat_id.clone();
        let now = now_ms();
        let _ = self
            .db
            .write(move |db| db.archive_chat(&chat_id_write, now))
            .await;
        self.host_events.emit(HostEvent::ChatSummaryChanged {
            chat_id: chat_id.clone(),
        });
    }

    /// Enqueues a tab close in FIFO DB order and emits `HostEvent::ChatSummaryChanged` after commit.
    pub fn close_chat_tab_detached(&self, chat_id: &ChatId) {
        let chat_id_write = chat_id.clone();
        let now = now_ms();
        let host_events = self.host_events.clone();

        self.db.write_detached(move |db| {
            let _ = db.close_chat_tab(&chat_id_write, now)?;
            host_events.emit(HostEvent::ChatSummaryChanged {
                chat_id: chat_id_write,
            });
            Ok(())
        });
    }

    /// Enqueues a chat archive in FIFO DB order and emits `HostEvent::ChatSummaryChanged` after commit.
    pub fn archive_chat_detached(&self, chat_id: &ChatId) {
        let chat_id_write = chat_id.clone();
        let now = now_ms();
        let host_events = self.host_events.clone();

        self.db.write_detached(move |db| {
            let _ = db.archive_chat(&chat_id_write, now)?;
            host_events.emit(HostEvent::ChatSummaryChanged {
                chat_id: chat_id_write,
            });
            Ok(())
        });
    }

    /// Closes a chat tab if it has persisted or live items, or deletes it if empty, emitting
    /// the matching `HostEvent` only after the SQLite transaction commits.
    pub fn close_or_delete_empty_chat_detached(
        &self,
        chat_id: &ChatId,
        live_has_items: bool,
        now: u64,
    ) {
        let old_chat_id = chat_id.clone();
        let host_events = self.host_events.clone();

        self.db.write_detached(move |db| {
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

    /// Enqueues a chat deletion in FIFO DB order and emits `HostEvent::ChatDeleted` after commit.
    pub fn delete_chat_detached(&self, chat_id: &ChatId) {
        let chat_id_write = chat_id.clone();
        let host_events = self.host_events.clone();

        self.db.write_detached(move |db| {
            if db.delete_chat(&chat_id_write, &ChatDeleteOptions::default())? {
                host_events.emit(HostEvent::ChatDeleted {
                    chat_id: chat_id_write,
                });
            }

            Ok(())
        });
    }

    pub async fn delete_chat(&self, chat_id: &ChatId) -> Result<bool, ChatError> {
        let _lifecycle = self.lock_chat_lifecycle(chat_id).await;
        self.close_chat_locked(chat_id, false).await;

        let chat_id_write = chat_id.clone();
        let deleted = self
            .db
            .write(move |db| db.delete_chat(&chat_id_write, &ChatDeleteOptions::default()))
            .await?;

        if deleted {
            self.host_events.emit(HostEvent::ChatDeleted {
                chat_id: chat_id.clone(),
            });
        }

        Ok(deleted)
    }
}
