//! Chat session creation, resume, attachment, MCP launch setup, and per-chat lifecycle locks.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use nmd_base::FieldUpdate;
use nmd_base::error::DomainErrorCode;
use nmd_base::id::{BotId, ChatId, ExternalChatId, ProviderId, WorkspaceId};
use nmd_chat_core::InitialTranscriptWindow;
use nmd_protocol::bot::BotSessionMode;
use nmd_protocol::chat::{ChatDelta, ChatPhase, ChatSnapshot, TranscriptItem, ViewSlots};
use nmd_protocol::workspace::{ChatLifecycle, ExternalChatSyncState, WorkspaceType};
use nmd_storage::mcp::McpServerConfig;
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::{ChatDeleteOptions, ChatRecord, ChatRecordUpdate};
use nmd_storage::{CoalesceKey, TranscriptStorageTarget};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, broadcast, mpsc};
use tracing::warn;

use crate::active_chat::{
    ActiveChat, ActiveChatInit, AttachClientPayload, ProviderSyncPayload, initial_window_from_page,
};
use crate::agent_client::{
    ChatSessionStart, ClientCapabilities, ClientEvent, InitializeOutcome, OpenSessionMode,
    OpenSessionRequest, ProviderTelemetryHandle, SharedAgentClient, build_workspace_roots,
    sanitize_additional_dirs,
};
use crate::client_factory::provider_auto_allow_mcp_in_auto_mode;
use crate::diff_builder::ensure_items_diffs_precomputed;
use crate::error::ChatError;
use crate::external_sessions::{inspect_chat_external_sync, resolve_resume_cwd};
use crate::handoff::{DEFAULT_HANDOFF_CHAR_BUDGET, build_fork_handoff_digest};
use crate::host_events::HostEvent;
use crate::mcp::{BotMcpContext, BuiltinMcpGrant, HTML_RENDER_MCP_SERVER_NAME};
use crate::runtime::{
    ChatRuntime, ChatTabOp, CommitMode, CreateChatRequest, DORMANT_CHAT_EVICT_MIN_IDLE_MS,
    INITIAL_ACTIVE_WINDOW_ITEMS, MAX_CACHED_DORMANT_CHATS, ResumeChatRequest, WriteCommit,
    new_local_chat_record,
};
use crate::time::now_ms;
use crate::view_publisher::DEFAULT_PAGE_SIZE;

pub(super) struct SpawnedChatClient {
    pub(super) client: SharedAgentClient,
    pub(super) events_rx: mpsc::UnboundedReceiver<ClientEvent>,
    pub(super) init_outcome: InitializeOutcome,
    pub(super) additional_dirs: Vec<String>,
    pub(super) merged_mcp: Vec<McpServerConfig>,
}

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
                        warn!(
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

        if resolved_user_servers.iter().any(|srv| {
            srv.name
                .trim()
                .eq_ignore_ascii_case(HTML_RENDER_MCP_SERVER_NAME)
        }) {
            return Ok(resolved_user_servers);
        }

        let mcp_server = self.ensure_mcp_server().await?;
        let workspace_roots_raw = build_workspace_roots(cwd, additional_dirs);

        let grant = BuiltinMcpGrant {
            chat_id: chat_id.clone(),
            workspace_roots: workspace_roots_raw.iter().map(PathBuf::from).collect(),
            allow_file_read: allow_html_file_read,
            bot_context,
        };

        // Harnesses backed by a shared pooled server reuse a scoped MCP grant across chats
        // sharing the same workspace roots and bot context so process pooling stays intact.
        let shared_scope_prefix = self
            .harnesses
            .get(provider.ty())
            .filter(|harness| harness.capabilities().uses_shared_mcp_grant)
            .and_then(|harness| harness.runtime().shared_mcp_grant_scope(&provider.id));

        let endpoint = if let Some(prefix) = shared_scope_prefix {
            let roots_key = workspace_roots_raw.join("\0");

            let scope_key = match &grant.bot_context {
                Some(ctx) => format!(
                    "{prefix}:{roots_key}:file_read={allow_html_file_read}:bot={}:mode={}",
                    ctx.bot_id.as_str(),
                    ctx.mode.as_str()
                ),
                None => format!("{prefix}:{roots_key}:file_read={allow_html_file_read}"),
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
    ) -> Result<SpawnedChatClient, ChatError> {
        let (env_overrides, unset_env) = self.resolve_provider_env(provider).await?;
        let (additional_dirs, workspace_bot_id) = self
            .resolve_workspace_session_context(workspace_id, cwd)
            .await?;

        let effective_bot_context = bot_context.or_else(|| {
            workspace_bot_id.map(|bot_id| BotMcpContext {
                bot_id,
                mode: BotSessionMode::Normal,
                is_worker_session: false,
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

        let mut req = self.build_spawn_request(
            provider.clone(),
            PathBuf::from(cwd),
            env_overrides,
            unset_env,
        );
        req.additional_dirs = additional_dirs.clone();
        req.mcp_servers = merged_mcp.clone();
        req.telemetry = Some(ProviderTelemetryHandle::new(
            provider.id.clone(),
            Arc::new(self.quota_service.clone()),
        ));

        if self
            .harnesses
            .get(provider.ty())
            .is_some_and(|harness| harness.capabilities().supports_custom_endpoint_reload)
            && self.provider_has_custom_endpoint(provider)
        {
            req.discovered_models = self.load_provider_discovered_models(&provider.id).await;
        }

        let (client, events_rx) = match self.spawn_client(req).await {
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

        Ok(SpawnedChatClient {
            client,
            events_rx,
            init_outcome,
            additional_dirs,
            merged_mcp,
        })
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
    fn build_active_chat_init(
        &self,
        record: ChatRecord,
        initial_window: InitialTranscriptWindow,
        initial_slots: ViewSlots,
        capabilities: ClientCapabilities,
        client: Option<SharedAgentClient>,
        events_rx: Option<mpsc::UnboundedReceiver<ClientEvent>>,
        auto_allow_mcp_in_auto_mode: bool,
    ) -> ActiveChatInit {
        ActiveChatInit {
            record,
            initial_window,
            initial_slots,
            capabilities,
            client,
            events_rx,
            publisher_config: self.publisher_config(),
            db: self.db.clone(),
            blobs: Arc::clone(&self.blobs),
            harnesses: Arc::clone(&self.harnesses),
            thought_level_memory: Some(Arc::clone(&self.thought_level_memory)),
            mcp_approvals: Some(Arc::clone(&self.mcp_approvals)),
            auto_allow_mcp_in_auto_mode,
            prompt_injector: self.prompt_injector.read().clone(),
            host_events: Some(self.host_events.clone()),
        }
    }

    fn register_dormant_if_absent(
        &self,
        chat_id: &ChatId,
        dormant: Arc<ActiveChat>,
        emit_summary_event: bool,
    ) -> Arc<ActiveChat> {
        let handle = self.resolve_tokio_handle();
        dormant.set_tokio_handle(handle);
        dormant.set_external_sync_monitoring_enabled(self.is_external_sync_monitoring_enabled());

        let (registered, was_inserted) = {
            let mut chats = self.active_chats.lock();

            if let Some(existing) = chats.get(chat_id)
                && !existing.is_closed()
            {
                (Arc::clone(existing), false)
            } else {
                chats.insert(chat_id.clone(), Arc::clone(&dormant));
                (dormant, true)
            }
        };

        if was_inserted && emit_summary_event {
            self.emit_chat_summary_changed(chat_id);
        }

        registered
    }

    async fn open_session_with_fallback(
        &self,
        client: &SharedAgentClient,
        chat_id: &ChatId,
        primary_req: OpenSessionRequest,
        fallback_cwd: Option<String>,
        fallback_warning: &str,
    ) -> Result<(ChatSessionStart, bool), ChatError> {
        let additional_dirs = primary_req.additional_dirs.clone();
        let mcp_servers = primary_req.mcp_servers.clone();

        match client.open_session(primary_req).await {
            Ok(started) => Ok((started, true)),
            Err(error)
                if error.code() == DomainErrorCode::AuthRequired || fallback_cwd.is_none() =>
            {
                self.abort_client_setup(client, chat_id, Some(&error)).await;
                Err(error)
            }
            Err(error) => {
                warn!(chat_id = chat_id.as_str(), error = %error, "{fallback_warning}");

                match client
                    .open_session(OpenSessionRequest::start(
                        fallback_cwd.unwrap_or_default(),
                        additional_dirs,
                        mcp_servers,
                    ))
                    .await
                {
                    Ok(fallback) => Ok((fallback, false)),
                    Err(start_error) => {
                        self.abort_client_setup(client, chat_id, Some(&start_error))
                            .await;
                        Err(start_error)
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn open_and_register_active_chat(
        &self,
        chat_id: ChatId,
        record: ChatRecord,
        initial_window: InitialTranscriptWindow,
        initial_slots: ViewSlots,
        capabilities: ClientCapabilities,
        client: SharedAgentClient,
        events_rx: mpsc::UnboundedReceiver<ClientEvent>,
        provider: &ProviderConfig,
        monitoring_enabled: bool,
    ) -> Arc<ActiveChat> {
        let init = self.build_active_chat_init(
            record,
            initial_window,
            initial_slots,
            capabilities,
            Some(client),
            Some(events_rx),
            provider_auto_allow_mcp_in_auto_mode(&self.harnesses, provider),
        );
        let active = ActiveChat::open(init).await;
        active.set_external_sync_monitoring_enabled(monitoring_enabled);
        self.register_active_chat(chat_id, Arc::clone(&active));

        active
    }

    pub async fn create_chat(
        &self,
        request: CreateChatRequest,
    ) -> Result<Arc<ActiveChat>, ChatError> {
        let mut record = new_local_chat_record(
            &request.workspace_id,
            &request.provider,
            request.cwd.clone(),
            request.title.as_deref(),
        );
        let chat_id = record.chat_id.clone();
        let bot_context = request.bot_session.as_ref().map(BotMcpContext::from);

        let spawned = self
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

        let session_start = match spawned
            .client
            .open_session(OpenSessionRequest::start(
                request.cwd,
                spawned.additional_dirs,
                spawned.merged_mcp,
            ))
            .await
        {
            Ok(started) => started,
            Err(error) => {
                self.abort_client_setup(&spawned.client, &chat_id, None)
                    .await;
                return Err(error);
            }
        };

        record.external_chat_id = session_start.external_chat_id;
        record.backend_meta.bot_session = request.bot_session;

        let record_for_write = record.clone();

        if let Err(error) = self
            .db
            .write(move |db| db.upsert_chat(&record_for_write))
            .await
        {
            self.abort_client_setup(&spawned.client, &chat_id, None)
                .await;
            return Err(ChatError::Storage(error));
        }

        self.cache_discovered_models_from_slots(&request.provider, &session_start.config_options);

        let initial_slots = ViewSlots {
            phase: ChatPhase::Ready,
            title: record.title.clone(),
            config_options: session_start.config_options,
            commands: session_start.commands,
            supports_images: Some(spawned.init_outcome.capabilities.supports_images),
            steering_mode: spawned.init_outcome.capabilities.steering_mode,
            ..ViewSlots::default()
        };

        Ok(self
            .open_and_register_active_chat(
                chat_id,
                record,
                InitialTranscriptWindow::Empty,
                initial_slots,
                spawned.init_outcome.capabilities,
                spawned.client,
                spawned.events_rx,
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

        let (record, persisted_window) = self
            .db
            .read(move |db| {
                let Some(record) = db.get_chat(&req_chat_id)? else {
                    return Ok(None);
                };

                let mut page = db.load_transcript_page(
                    TranscriptStorageTarget::Main(&req_chat_id),
                    None,
                    INITIAL_ACTIVE_WINDOW_ITEMS,
                )?;
                ensure_items_diffs_precomputed(&mut page.items);

                Ok(Some((record, initial_window_from_page(page))))
            })
            .await?
            .ok_or_else(|| Self::chat_not_found(&request.chat_id))?;

        let bot_context = request.bot_context.or_else(|| {
            record
                .backend_meta
                .bot_session
                .as_ref()
                .map(BotMcpContext::from)
        });

        let spawned = self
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
            if is_local_placeholder && spawned.init_outcome.capabilities.supports_fork {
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
            let (primary_req, fallback_cwd, warn_msg) = match native_fork_source_id {
                Some(source_external_id) => (
                    OpenSessionRequest::with_mode(
                        OpenSessionMode::Fork(source_external_id),
                        record.cwd.clone(),
                        spawned.additional_dirs,
                        spawned.merged_mcp,
                    ),
                    Some(record.cwd.clone()),
                    "native fork failed during resume; falling back to fresh session with handoff digest",
                ),
                None => (
                    OpenSessionRequest::start(
                        record.cwd.clone(),
                        spawned.additional_dirs,
                        spawned.merged_mcp,
                    ),
                    None,
                    "",
                ),
            };

            let used_fork_primary = fallback_cwd.is_some();

            let (started, used_primary) = self
                .open_session_with_fallback(
                    &spawned.client,
                    &request.chat_id,
                    primary_req,
                    fallback_cwd,
                    warn_msg,
                )
                .await?;

            (started, used_fork_primary && used_primary, None)
        } else {
            let resume_cwd = resolve_resume_cwd(&record);
            let caps = &spawned.init_outcome.capabilities;

            let (primary_req, fallback_cwd) = if caps.supports_resume {
                (
                    OpenSessionRequest::with_mode(
                        OpenSessionMode::Resume(record.external_chat_id.clone()),
                        resume_cwd,
                        spawned.additional_dirs,
                        spawned.merged_mcp,
                    ),
                    Some(record.cwd.clone()),
                )
            } else if caps.supports_load {
                (
                    OpenSessionRequest::with_mode(
                        OpenSessionMode::Load(record.external_chat_id.clone()),
                        resume_cwd,
                        spawned.additional_dirs,
                        spawned.merged_mcp,
                    ),
                    Some(record.cwd.clone()),
                )
            } else {
                (
                    OpenSessionRequest::start(
                        record.cwd.clone(),
                        spawned.additional_dirs,
                        spawned.merged_mcp,
                    ),
                    None,
                )
            };

            let (started, used_primary) = self
                .open_session_with_fallback(
                    &spawned.client,
                    &request.chat_id,
                    primary_req,
                    fallback_cwd,
                    "native session resume failed; starting fresh session",
                )
                .await?;

            let persisted_slice = initial_window_items(&persisted_window);

            let fallback_handoff =
                (!used_primary && has_external_import && !persisted_slice.is_empty())
                    .then(|| {
                        build_fork_handoff_digest(
                            record.effective_title(),
                            persisted_slice,
                            record.chat_type,
                            DEFAULT_HANDOFF_CHAR_BUDGET,
                        )
                    })
                    .flatten();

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
            self.abort_client_setup(&spawned.client, &request.chat_id, None)
                .await;
            return Err(Self::chat_not_found(&request.chat_id));
        };

        self.cache_discovered_models_from_slots(&request.provider, &session_start.config_options);

        let active = if let Some(dormant) = self.get_active_chat(&request.chat_id) {
            let handle = self.resolve_tokio_handle();
            dormant.set_tokio_handle(handle);

            let pending_handoff = if used_native_fork {
                FieldUpdate::Clear
            } else if let Some(digest) = imported_handoff_fallback {
                FieldUpdate::Set(digest)
            } else {
                FieldUpdate::Unchanged
            };

            dormant
                .attach_client_with_payload(AttachClientPayload {
                    external_chat_id: session_start.external_chat_id,
                    capabilities: spawned.init_outcome.capabilities,
                    client: spawned.client,
                    events_rx: spawned.events_rx,
                    provider_sync: Some(ProviderSyncPayload {
                        provider_id: request.provider.id.clone(),
                        provider_kind: request.provider.ty(),
                        thought_level_memory: Some(Arc::clone(&self.thought_level_memory)),
                    }),
                    pending_handoff,
                    external_sync_monitoring: Some(monitoring_enabled),
                    allow_local_watermark_sync: Some(allow_watermark_sync),
                    auto_allow_mcp_in_auto_mode: Some(provider_auto_allow_mcp_in_auto_mode(
                        &self.harnesses,
                        &request.provider,
                    )),
                    config_options: session_start.config_options,
                    commands: session_start.commands,
                })
                .await;

            dormant
        } else {
            let initial_slots = ViewSlots {
                phase: ChatPhase::Ready,
                title: updated_record.effective_title().to_string(),
                config_options: session_start.config_options,
                commands: session_start.commands,
                plan: updated_record.plan.clone(),
                usage: updated_record.usage,
                supports_images: Some(spawned.init_outcome.capabilities.supports_images),
                steering_mode: spawned.init_outcome.capabilities.steering_mode,
                ..ViewSlots::default()
            };

            let opened = self
                .open_and_register_active_chat(
                    request.chat_id,
                    updated_record,
                    persisted_window,
                    initial_slots,
                    spawned.init_outcome.capabilities,
                    spawned.client,
                    spawned.events_rx,
                    &request.provider,
                    monitoring_enabled,
                )
                .await;
            opened.set_allow_local_external_watermark_sync(allow_watermark_sync);

            opened
        };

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
        let initial_slots = dormant_slots_from_record(&record);

        let dormant = ActiveChat::open_empty(self.build_active_chat_init(
            record,
            InitialTranscriptWindow::Empty,
            initial_slots,
            ClientCapabilities::default(),
            None,
            None,
            provider_auto_allow_mcp_in_auto_mode(&self.harnesses, provider),
        ));

        self.register_dormant_if_absent(&chat_id, dormant, false)
    }

    pub async fn attach_chat(
        &self,
        chat_id: &ChatId,
        page_size: Option<usize>,
    ) -> Result<(ChatSnapshot, broadcast::Receiver<ChatDelta>), ChatError> {
        if let Some(active) = self.get_active_chat(chat_id)
            && let Some(attached) = active.try_attach(page_size).await
        {
            if self.dormant_chat_count() > MAX_CACHED_DORMANT_CHATS {
                let _ = self
                    .evict_idle_dormant_chats(
                        MAX_CACHED_DORMANT_CHATS,
                        DORMANT_CHAT_EVICT_MIN_IDLE_MS,
                        Some(chat_id),
                    )
                    .await;
            }

            return Ok(attached);
        }

        let chat_id_read = chat_id.clone();
        let harnesses_read = Arc::clone(&self.harnesses);
        let initial_limit = INITIAL_ACTIVE_WINDOW_ITEMS.max(page_size.unwrap_or(DEFAULT_PAGE_SIZE));

        let (record, persisted_window, auto_allow_mcp_in_auto_mode) = self
            .db
            .read(move |db| {
                let Some(record) = db.get_chat(&chat_id_read)? else {
                    return Ok(None);
                };

                let mut page = db.load_transcript_page(
                    TranscriptStorageTarget::Main(&chat_id_read),
                    None,
                    initial_limit,
                )?;
                ensure_items_diffs_precomputed(&mut page.items);
                let resolved_provider_id = record
                    .provider_id
                    .clone()
                    .unwrap_or_else(|| ProviderId::from(record.provider_type.as_str()));

                let auto_allow_mcp = db
                    .get_provider(&resolved_provider_id)
                    .ok()
                    .flatten()
                    .is_some_and(|provider| {
                        provider_auto_allow_mcp_in_auto_mode(&harnesses_read, &provider)
                    });

                Ok(Some((
                    record,
                    initial_window_from_page(page),
                    auto_allow_mcp,
                )))
            })
            .await?
            .ok_or_else(|| Self::chat_not_found(chat_id))?;

        let initial_slots = dormant_slots_from_record(&record);

        let dormant = ActiveChat::open(self.build_active_chat_init(
            record,
            persisted_window,
            initial_slots,
            ClientCapabilities::default(),
            None,
            None,
            auto_allow_mcp_in_auto_mode,
        ))
        .await;

        let registered = self.register_dormant_if_absent(chat_id, dormant, true);
        let attached = registered.attach(page_size).await;

        if self.dormant_chat_count() > MAX_CACHED_DORMANT_CHATS {
            let _ = self
                .evict_idle_dormant_chats(
                    MAX_CACHED_DORMANT_CHATS,
                    DORMANT_CHAT_EVICT_MIN_IDLE_MS,
                    Some(chat_id),
                )
                .await;
        }

        Ok(attached)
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

    pub(super) fn try_lock_chat_lifecycle(
        &self,
        chat_id: &ChatId,
    ) -> Option<ChatLifecycleGuard<'_>> {
        let lock = self.chat_lifecycle_lock(chat_id);

        let guard = match Arc::clone(&lock).try_lock_owned() {
            Ok(guard) => guard,
            Err(_) => {
                self.prune_unused_lifecycle_state(chat_id, &lock);
                return None;
            }
        };

        Some(ChatLifecycleGuard {
            runtime: self,
            chat_id: chat_id.clone(),
            lock,
            _guard: Some(guard),
        })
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

    fn set_chat_hibernated_coalesced(&self, chat_id: &ChatId, hibernated: bool) -> u64 {
        let epoch = self.bump_chat_lifecycle_epoch(chat_id, hibernated);
        let chat_id_write = chat_id.clone();
        let host_events = self.host_events.clone();

        self.db
            .write_coalesced(CoalesceKey::ChatHibernated(chat_id.clone()), move |db| {
                if db
                    .update_chat(
                        &chat_id_write,
                        &ChatRecordUpdate {
                            hibernated: Some(hibernated),
                            ..ChatRecordUpdate::default()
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

    /// Synchronously records hibernation intent via coalesced write and returns an epoch token for
    /// [`Self::finish_hibernate_chat`], preventing out-of-order teardown if the user resumes
    /// before the async hibernation task starts.
    pub fn begin_hibernate_chat(&self, chat_id: &ChatId) -> u64 {
        self.set_chat_hibernated_coalesced(chat_id, true)
    }

    /// Synchronously clears the persisted hibernation flag via coalesced write and advances the
    /// lifecycle epoch so any queued hibernation teardown for an older epoch becomes a no-op.
    pub fn begin_resume_chat(&self, chat_id: &ChatId) -> u64 {
        self.set_chat_hibernated_coalesced(chat_id, false)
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
            self.invalidate_provider_pools(Some(&provider_id)).await;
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

    /// Persists a tab-level chat mutation (`Close`, `Archive`, or `Delete`) in FIFO DB order and
    /// emits the matching `HostEvent` only after SQLite commits.
    pub fn commit_chat_tab_op(
        &self,
        chat_id: &ChatId,
        op: ChatTabOp,
        mode: CommitMode,
    ) -> WriteCommit<bool> {
        let chat_id_write = chat_id.clone();
        let chat_id_event = chat_id.clone();
        let now = now_ms();

        self.commit_write_and_emit(
            mode,
            move |db| match op {
                ChatTabOp::Close => {
                    let _ = db.close_chat_tab(&chat_id_write, now)?;
                    Ok(true)
                }
                ChatTabOp::Archive => {
                    let _ = db.archive_chat(&chat_id_write, now)?;
                    Ok(true)
                }
                ChatTabOp::Delete => {
                    Ok(db.delete_chat(&chat_id_write, &ChatDeleteOptions::default())?)
                }
            },
            move |changed| {
                changed.then(|| match op {
                    ChatTabOp::Close | ChatTabOp::Archive => HostEvent::ChatSummaryChanged {
                        chat_id: chat_id_event,
                    },
                    ChatTabOp::Delete => HostEvent::ChatDeleted {
                        chat_id: chat_id_event,
                    },
                })
            },
        )
    }

    /// Closes a chat tab if it has persisted or live items, or deletes it if empty, emitting
    /// the matching `HostEvent` only after the SQLite transaction commits.
    pub fn commit_close_or_delete_empty_chat(
        &self,
        chat_id: &ChatId,
        live_has_items: bool,
        now: u64,
        mode: CommitMode,
    ) -> WriteCommit<Option<HostEvent>> {
        let old_chat_id = chat_id.clone();

        self.commit_write(
            mode,
            move |db| {
                let event = db.transaction(|tx| {
                    if tx.read().get_chat(&old_chat_id)?.is_none() {
                        return Ok(None);
                    }

                    let db_has_items = tx
                        .read()
                        .get_transcript_tail(&old_chat_id, 1)
                        .map(|tail| tail.total_items > 0)
                        .unwrap_or(false);

                    if live_has_items || db_has_items {
                        let _ = tx.close_chat_tab(&old_chat_id, now)?;
                        Ok(Some(HostEvent::ChatSummaryChanged {
                            chat_id: old_chat_id.clone(),
                        }))
                    } else {
                        let _ = tx.delete_chat(&old_chat_id, &ChatDeleteOptions::default())?;
                        Ok(Some(HostEvent::ChatDeleted {
                            chat_id: old_chat_id.clone(),
                        }))
                    }
                })?;

                Ok(event)
            },
            |_db, event, events| {
                if let Some(ev) = event.clone() {
                    events.emit(ev);
                }
            },
        )
    }

    pub async fn close_chat(&self, chat_id: &ChatId) {
        let _lifecycle = self.lock_chat_lifecycle(chat_id).await;
        self.close_chat_locked(chat_id, true).await;
        let _ = self
            .commit_chat_tab_op(chat_id, ChatTabOp::Close, CommitMode::Await)
            .wait()
            .await;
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
        let _ = self
            .commit_chat_tab_op(chat_id, ChatTabOp::Archive, CommitMode::Await)
            .wait()
            .await;
    }

    pub async fn delete_chat(&self, chat_id: &ChatId) -> Result<bool, ChatError> {
        let _lifecycle = self.lock_chat_lifecycle(chat_id).await;
        self.close_chat_locked(chat_id, false).await;
        self.commit_chat_tab_op(chat_id, ChatTabOp::Delete, CommitMode::Await)
            .wait()
            .await
    }
}

fn initial_window_items(window: &InitialTranscriptWindow) -> &[TranscriptItem] {
    match window {
        InitialTranscriptWindow::Empty => &[],
        InitialTranscriptWindow::CompleteUnpersisted(items)
        | InitialTranscriptWindow::PersistedComplete(items)
        | InitialTranscriptWindow::PersistedTail { items, .. } => items.as_slice(),
    }
}

fn dormant_slots_from_record(record: &ChatRecord) -> ViewSlots {
    ViewSlots {
        phase: ChatPhase::Idle,
        title: record.effective_title().to_string(),
        plan: record.plan.clone(),
        usage: record.usage,
        ..ViewSlots::default()
    }
}
