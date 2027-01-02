//! Remote workbench RPC handlers covering Side Chats, SQLite FTS global search, workspace CRUD
//! and Repo Script Trust approval, Provider/MCP management, diagnostics, and paired peer admin.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use getrandom::fill as fill_random_bytes;
use gpui_tokio::run_blocking;
use nmd_base::id::{ChatId, DeviceId, McpServerId, ProviderId, WorkspaceId};
use nmd_base::now_ms;
use nmd_chat::runtime::CommitMode;
use nmd_protocol::trust::RepoScriptFileDigest;
use nmd_protocol::workspace::{ChatLifecycle, ChatType, WorkspaceType};
use nmd_remote_core::encode_crockford_lower;
use nmd_remote_core::protocol::{
    REMOTE_PROTOCOL_MAJOR, RemoteCapabilityScopes, RemoteChatSearchHit, RemoteChatSummary,
    RemoteConnectionPath, RemoteError, RemoteErrorCode, RemoteGlobalSearchPayload,
    RemoteMcpServerScope, RemoteMcpServerSummary, RemoteMcpTransportKind, RemotePairedPeerSummary,
    RemoteRepoScriptTrustSummary, RemoteWorkbenchDiagnosticsPayload, RemoteWorkspaceSummary,
};
use nmd_storage::mcp::{McpServerConfig, McpServerScope, McpTransportConfig, normalize_mcp_server};
use nmd_storage::records::{
    ChatListFilter, GlobalSearchQuery, GlobalSearchScope, RepoScriptTrustRecord, WorkspaceConfig,
};
use serde_json::{Value, json};

use crate::host_service::RemoteHostService;
use crate::host_service::config::current_platform;
use crate::host_service::rpc::{chat_err, ok_response, to_json_value};

const MAX_SEARCH_LIMIT: usize = 100;

fn generate_prefixed_id(prefix: &str) -> String {
    let mut raw = [0u8; 10];
    let _ = fill_random_bytes(&mut raw);
    format!("{prefix}_{}", encode_crockford_lower(&raw))
}

pub(super) struct WorkspaceTrustApproveRequest {
    pub(super) workspace_id: WorkspaceId,
    pub(super) target_key: String,
    pub(super) latest_hash: Option<String>,
    pub(super) always_trust: Option<bool>,
    pub(super) approved_files: Vec<String>,
}

pub(super) struct McpServerUpsertRequest {
    pub(super) id: Option<McpServerId>,
    pub(super) name: String,
    pub(super) scope: RemoteMcpServerScope,
    pub(super) workspace_id: Option<WorkspaceId>,
    pub(super) transport: RemoteMcpTransportKind,
    pub(super) command: Option<String>,
    pub(super) args: Vec<String>,
    pub(super) url: Option<String>,
    pub(super) enabled: Option<bool>,
}

fn summarize_mcp_server(server: &McpServerConfig) -> RemoteMcpServerSummary {
    let scope = match server.scope {
        McpServerScope::Global => RemoteMcpServerScope::Global,
        McpServerScope::Workspace => RemoteMcpServerScope::Workspace,
    };

    let (transport, command, args, url, secret_entry_count) = match &server.transport {
        McpTransportConfig::Stdio {
            command, args, env, ..
        } => (
            RemoteMcpTransportKind::Stdio,
            Some(command.clone()),
            args.clone(),
            None,
            env.len() as u32,
        ),
        McpTransportConfig::Http { url, headers, .. } => (
            RemoteMcpTransportKind::Http,
            None,
            Vec::new(),
            Some(url.clone()),
            headers.len() as u32,
        ),
        McpTransportConfig::Sse { url, headers, .. } => (
            RemoteMcpTransportKind::Sse,
            None,
            Vec::new(),
            Some(url.clone()),
            headers.len() as u32,
        ),
    };

    RemoteMcpServerSummary {
        id: server.id.clone(),
        name: server.name.clone(),
        scope,
        workspace_id: server.workspace_id.clone(),
        transport,
        command,
        args,
        url,
        secret_entry_count,
        enabled: server.enabled,
        updated_at_ms: server.updated_at_ms,
    }
}

impl RemoteHostService {
    pub(super) async fn rpc_side_chat_list(
        &self,
        parent_chat_id: ChatId,
    ) -> Result<Value, RemoteError> {
        let filter = ChatListFilter {
            workspace_id: None,
            include_archived: false,
            include_bot_homes: true,
            chat_type: Some(ChatType::Side),
            parent_chat_id: Some(parent_chat_id),
        };

        let records = self
            .inner
            .runtime
            .db()
            .read(move |db| db.list_chats(&filter))
            .await
            .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

        let summaries: Vec<RemoteChatSummary> = records
            .into_iter()
            .map(|rec| self.record_to_summary(rec))
            .collect();

        to_json_value(summaries)
    }

    pub(super) async fn rpc_side_chat_create(
        &self,
        parent_chat_id: ChatId,
        title: Option<String>,
    ) -> Result<Value, RemoteError> {
        let record = self
            .inner
            .runtime
            .create_side_chat(&parent_chat_id, title)
            .await
            .map_err(chat_err)?;

        to_json_value(self.record_to_summary(record))
    }

    pub(super) async fn rpc_side_chat_promote(
        &self,
        chat_id: ChatId,
    ) -> Result<Value, RemoteError> {
        let updated = self
            .inner
            .runtime
            .promote_side_chat(&chat_id)
            .await
            .map_err(chat_err)?
            .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Side chat not found"))?;

        to_json_value(self.record_to_summary(updated))
    }

    pub(super) async fn rpc_side_chat_delete(&self, chat_id: ChatId) -> Result<Value, RemoteError> {
        self.inner
            .runtime
            .delete_chat(&chat_id)
            .await
            .map_err(chat_err)?;

        ok_response()
    }

    pub(super) async fn rpc_chats_search(
        &self,
        query: String,
        workspace_id: Option<WorkspaceId>,
        limit: Option<u32>,
    ) -> Result<Value, RemoteError> {
        let trimmed = query.trim().to_string();

        if trimmed.is_empty() {
            return to_json_value(RemoteGlobalSearchPayload {
                query: trimmed,
                hits: Vec::new(),
                backfill_pending: false,
            });
        }

        let capped = limit.map_or(30, |n| (n as usize).clamp(1, MAX_SEARCH_LIMIT));

        let search_query = GlobalSearchQuery {
            raw_query: trimmed.clone(),
            scope: GlobalSearchScope::Conversations,
            workspace_id,
            provider_id: None,
            include_closed: true,
            include_archived: true,
            include_tool_outputs: false,
            titles_only: false,
            limit: capped,
        };

        let response = self
            .inner
            .runtime
            .db()
            .read(move |db| db.global_search(&search_query))
            .await
            .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

        let hits: Vec<RemoteChatSearchHit> = response
            .conversations
            .into_iter()
            .map(|hit| RemoteChatSearchHit {
                chat_id: hit.chat_id,
                workspace_id: hit.workspace_id,
                workspace_name: hit.workspace_name,
                provider_id: hit.provider_id,
                provider_type: hit.provider_type,
                lifecycle: hit.lifecycle,
                title: hit.title.text,
                snippet: hit.snippet.map(|s| s.text),
                matched_turn: hit.matched_turn,
                match_count: hit.content_match_count as u32,
                updated_at_ms: hit.updated_at_ms,
            })
            .collect();

        to_json_value(RemoteGlobalSearchPayload {
            query: trimmed,
            hits,
            backfill_pending: response.indexing_in_progress,
        })
    }

    pub(super) async fn rpc_workspace_add(
        &self,
        name: String,
        root_path: String,
        default_provider_id: Option<ProviderId>,
    ) -> Result<Value, RemoteError> {
        let trimmed_name = name.trim().to_string();
        let trimmed_path = root_path.trim().to_string();

        if trimmed_name.is_empty() || trimmed_path.is_empty() {
            return Err(RemoteError::new(
                RemoteErrorCode::BadRequest,
                "Workspace name and rootPath are required",
            ));
        }

        let canonical_root = run_blocking(move || -> Result<String, RemoteError> {
            let p = PathBuf::from(&trimmed_path);

            let meta = fs::metadata(&p).map_err(|err| {
                RemoteError::new(
                    RemoteErrorCode::NotFound,
                    format!("Workspace directory unavailable: {err}"),
                )
            })?;

            if !meta.is_dir() {
                return Err(RemoteError::new(
                    RemoteErrorCode::BadRequest,
                    "Workspace rootPath must be an existing directory",
                ));
            }

            let canonical = fs::canonicalize(&p).unwrap_or(p);

            Ok(canonical.to_string_lossy().into_owned())
        })
        .await
        .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))??;

        let now = now_ms();
        let ws_id = WorkspaceId::new(generate_prefixed_id("ws"));

        let config = WorkspaceConfig {
            id: ws_id.clone(),
            name: trimmed_name,
            root_path: canonical_root.clone(),
            additional_dirs: Vec::new(),
            trust_policy: None,
            default_provider_id: default_provider_id.clone(),
            workspace_type: WorkspaceType::Standard,
            bot_id: None,
            temporary: false,
            pinned: false,
            created_at_ms: now,
            updated_at_ms: now,
        };

        self.inner
            .runtime
            .upsert_workspace(&config, None)
            .await
            .map_err(chat_err)?;

        let branch_info = self
            .inner
            .runtime
            .git_branch()
            .get_branch(Path::new(&canonical_root))
            .await;

        to_json_value(RemoteWorkspaceSummary {
            id: config.id,
            name: config.name,
            root_path: config.root_path,
            default_provider_id: config.default_provider_id,
            git_branch: branch_info.branch.or(branch_info.commit_short),
            changed_files_count: None,
            temporary: config.temporary,
            pinned: config.pinned,
            updated_at_ms: config.updated_at_ms,
        })
    }

    pub(super) async fn rpc_workspace_update(
        &self,
        workspace_id: WorkspaceId,
        name: Option<String>,
        default_provider_id: Option<ProviderId>,
        pinned: Option<bool>,
    ) -> Result<Value, RemoteError> {
        let mut ws = self.resolve_workspace(&workspace_id).await?;

        if let Some(new_name) = name {
            let trimmed = new_name.trim();

            if trimmed.is_empty() {
                return Err(RemoteError::new(
                    RemoteErrorCode::BadRequest,
                    "Workspace name must not be empty",
                ));
            }

            ws.name = trimmed.to_string();
        }

        if let Some(provider_id) = default_provider_id {
            ws.default_provider_id = Some(provider_id);
        }

        if let Some(is_pinned) = pinned {
            ws.pinned = is_pinned;
        }

        ws.updated_at_ms = now_ms();

        self.inner
            .runtime
            .upsert_workspace(&ws, None)
            .await
            .map_err(chat_err)?;

        let branch_info = self
            .inner
            .runtime
            .git_branch()
            .get_branch(Path::new(&ws.root_path))
            .await;

        to_json_value(RemoteWorkspaceSummary {
            id: ws.id,
            name: ws.name,
            root_path: ws.root_path,
            default_provider_id: ws.default_provider_id,
            git_branch: branch_info.branch.or(branch_info.commit_short),
            changed_files_count: None,
            temporary: ws.temporary,
            pinned: ws.pinned,
            updated_at_ms: ws.updated_at_ms,
        })
    }

    pub(super) async fn rpc_workspace_remove(
        &self,
        workspace_id: WorkspaceId,
        keep_data: Option<bool>,
    ) -> Result<Value, RemoteError> {
        let _ = self.resolve_workspace(&workspace_id).await?;

        if keep_data.unwrap_or(true) {
            self.inner
                .runtime
                .commit_workspace_remove_keep_data(&workspace_id, now_ms(), CommitMode::Await)
                .wait()
                .await
                .map_err(chat_err)?;
        } else {
            self.inner
                .runtime
                .commit_workspace_delete(&workspace_id, Vec::new(), CommitMode::Await)
                .wait()
                .await
                .map_err(chat_err)?;
        }

        ok_response()
    }

    pub(super) async fn rpc_workspace_hibernate_all(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Value, RemoteError> {
        let _ = self.resolve_workspace(&workspace_id).await?;
        let chats = self
            .list_remote_chats_filtered(Some(workspace_id), false, false, None, None)
            .await;

        let mut count = 0usize;

        for chat in chats {
            if !chat.is_hibernated {
                self.inner.runtime.hibernate_chat(&chat.chat_id).await;
                count += 1;
            }
        }

        Ok(json!({ "hibernated": count }))
    }

    pub(super) async fn rpc_workspace_close_tabs(
        &self,
        workspace_id: WorkspaceId,
        keep_chat_id: Option<ChatId>,
    ) -> Result<Value, RemoteError> {
        let _ = self.resolve_workspace(&workspace_id).await?;
        let chats = self
            .list_remote_chats_filtered(Some(workspace_id), false, false, None, None)
            .await;

        let mut count = 0usize;

        for chat in chats {
            if !chat.pinned && keep_chat_id.as_ref() != Some(&chat.chat_id) {
                self.inner.runtime.close_chat(&chat.chat_id).await;
                count += 1;
            }
        }

        Ok(json!({ "closed": count }))
    }

    pub(super) async fn rpc_workspace_list_removed(&self) -> Result<Value, RemoteError> {
        let removed = self
            .inner
            .runtime
            .db()
            .read(|db| db.list_removed_workspaces())
            .await
            .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

        let summaries: Vec<RemoteWorkspaceSummary> = removed
            .into_iter()
            .map(|ws| RemoteWorkspaceSummary {
                id: ws.id,
                name: ws.name,
                root_path: ws.root_path,
                default_provider_id: ws.default_provider_id,
                git_branch: None,
                changed_files_count: None,
                temporary: ws.temporary,
                pinned: ws.pinned,
                updated_at_ms: ws.updated_at_ms,
            })
            .collect();

        to_json_value(summaries)
    }

    pub(super) async fn rpc_workspace_restore(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Value, RemoteError> {
        let lookup_id = workspace_id.clone();

        let removed = self
            .inner
            .runtime
            .db()
            .read(move |db| {
                let list = db.list_removed_workspaces()?;
                Ok(list.into_iter().find(|ws| ws.id == lookup_id))
            })
            .await
            .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?
            .ok_or_else(|| {
                RemoteError::new(RemoteErrorCode::NotFound, "Removed workspace not found")
            })?;

        let mut restored = removed;
        restored.updated_at_ms = now_ms();

        let ws_copy = restored.clone();

        self.inner
            .runtime
            .restore_workspace_with(restored, |_, _, _| Ok(()))
            .await
            .map_err(chat_err)?;

        let branch_info = self
            .inner
            .runtime
            .git_branch()
            .get_branch(Path::new(&ws_copy.root_path))
            .await;

        to_json_value(RemoteWorkspaceSummary {
            id: ws_copy.id,
            name: ws_copy.name,
            root_path: ws_copy.root_path,
            default_provider_id: ws_copy.default_provider_id,
            git_branch: branch_info.branch.or(branch_info.commit_short),
            changed_files_count: None,
            temporary: ws_copy.temporary,
            pinned: ws_copy.pinned,
            updated_at_ms: ws_copy.updated_at_ms,
        })
    }

    pub(super) async fn rpc_workspace_trust_list(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Value, RemoteError> {
        let _ = self.resolve_workspace(&workspace_id).await?;
        let ws_read = workspace_id.clone();

        let records = self
            .inner
            .runtime
            .db()
            .read(move |db| db.list_workspace_repo_script_trusts(&ws_read, None))
            .await
            .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

        let summaries: Vec<RemoteRepoScriptTrustSummary> = records
            .into_iter()
            .map(|rec| RemoteRepoScriptTrustSummary {
                workspace_id: rec.workspace_id,
                target_key: rec.target_key,
                latest_hash: rec.latest_hash,
                always_trust: rec.always_trust,
                approved_files: rec
                    .approved_files
                    .into_iter()
                    .map(|f| f.display_path)
                    .collect(),
                approved_at_ms: rec.approved_at_ms,
                updated_at_ms: rec.updated_at_ms,
            })
            .collect();

        to_json_value(summaries)
    }

    pub(super) async fn rpc_workspace_trust_approve(
        &self,
        req: WorkspaceTrustApproveRequest,
    ) -> Result<Value, RemoteError> {
        let _ = self.resolve_workspace(&req.workspace_id).await?;
        let target_key = req.target_key.trim().to_string();

        if target_key.is_empty() {
            return Err(RemoteError::new(
                RemoteErrorCode::BadRequest,
                "targetKey must not be empty",
            ));
        }

        let now = now_ms();
        let ws_id = req.workspace_id.clone();
        let latest_hash = req.latest_hash.clone();
        let always_trust = req.always_trust.unwrap_or(false);
        let approved_files_out = req.approved_files.clone();

        let approved_files: Vec<RepoScriptFileDigest> = req
            .approved_files
            .into_iter()
            .map(|display_path| RepoScriptFileDigest {
                display_path,
                sha256: latest_hash.clone().unwrap_or_default(),
            })
            .collect();

        let record = RepoScriptTrustRecord {
            workspace_id: ws_id.clone(),
            target_key: target_key.clone(),
            latest_hash: latest_hash.clone(),
            previous_hashes: Vec::new(),
            always_trust,
            approved_files,
            approved_at_ms: now,
            updated_at_ms: now,
        };

        self.inner
            .runtime
            .db()
            .write(move |db| db.upsert_repo_script_trust(&record))
            .await
            .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

        to_json_value(RemoteRepoScriptTrustSummary {
            workspace_id: ws_id,
            target_key,
            latest_hash,
            always_trust,
            approved_files: approved_files_out,
            approved_at_ms: now,
            updated_at_ms: now,
        })
    }

    pub(super) async fn rpc_provider_set_enabled(
        &self,
        provider_id: ProviderId,
        enabled: bool,
    ) -> Result<Value, RemoteError> {
        let mut provider = self.resolve_provider_by_id(&provider_id).await?;
        provider.enabled = enabled;

        let saved = self
            .inner
            .runtime
            .save_provider(&provider)
            .await
            .map_err(chat_err)?;

        let providers = self.list_remote_providers().await;

        let summary = providers
            .into_iter()
            .find(|p| p.id == saved.id)
            .ok_or_else(|| RemoteError::new(RemoteErrorCode::Internal, "Provider missing"))?;

        to_json_value(summary)
    }

    pub(super) async fn rpc_provider_probe(
        &self,
        provider_id: ProviderId,
    ) -> Result<Value, RemoteError> {
        let _ = self.resolve_provider_by_id(&provider_id).await?;

        let status = self
            .inner
            .runtime
            .probe_provider(&provider_id)
            .await
            .map_err(chat_err)?;

        to_json_value(status)
    }

    pub(super) async fn rpc_mcp_server_list(
        &self,
        workspace_id: Option<WorkspaceId>,
    ) -> Result<Value, RemoteError> {
        let cipher = Arc::clone(self.inner.runtime.cipher());

        let servers = self
            .inner
            .runtime
            .db()
            .read(move |db| match workspace_id {
                Some(ref ws_id) => db.list_workspace_mcp_servers(ws_id, &cipher),
                None => db.list_mcp_servers(&cipher),
            })
            .await
            .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

        let summaries: Vec<RemoteMcpServerSummary> =
            servers.iter().map(summarize_mcp_server).collect();

        to_json_value(summaries)
    }

    pub(super) async fn rpc_mcp_server_upsert(
        &self,
        req: McpServerUpsertRequest,
    ) -> Result<Value, RemoteError> {
        let cipher = Arc::clone(self.inner.runtime.cipher());
        let existing_id = req.id.clone();

        let existing = if let Some(ref target_id) = existing_id {
            let lookup = target_id.clone();

            self.inner
                .runtime
                .db()
                .read(move |db| {
                    let all = db.list_mcp_servers(&cipher)?;
                    Ok(all.into_iter().find(|s| s.id == lookup))
                })
                .await
                .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?
        } else {
            None
        };

        let scope = match req.scope {
            RemoteMcpServerScope::Global => McpServerScope::Global,
            RemoteMcpServerScope::Workspace => McpServerScope::Workspace,
        };

        if scope == McpServerScope::Workspace && req.workspace_id.is_none() {
            return Err(RemoteError::new(
                RemoteErrorCode::BadRequest,
                "workspaceId is required for workspace-scoped MCP servers",
            ));
        }

        let transport = match req.transport {
            RemoteMcpTransportKind::Stdio => {
                let command = req
                    .command
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        RemoteError::new(
                            RemoteErrorCode::BadRequest,
                            "command is required for stdio MCP servers",
                        )
                    })?
                    .to_string();

                let (env, share_via_http) = match existing.as_ref().map(|s| &s.transport) {
                    Some(McpTransportConfig::Stdio {
                        env,
                        share_via_http,
                        ..
                    }) => (env.clone(), *share_via_http),
                    _ => (Vec::new(), false),
                };

                McpTransportConfig::Stdio {
                    command,
                    args: req.args,
                    env,
                    share_via_http,
                }
            }
            RemoteMcpTransportKind::Http => {
                let url = req
                    .url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        RemoteError::new(
                            RemoteErrorCode::BadRequest,
                            "url is required for HTTP MCP servers",
                        )
                    })?
                    .to_string();

                let (headers, launch) = match existing.as_ref().map(|s| &s.transport) {
                    Some(McpTransportConfig::Http {
                        headers, launch, ..
                    }) => (headers.clone(), launch.clone()),
                    _ => (Vec::new(), None),
                };

                McpTransportConfig::Http {
                    url,
                    headers,
                    launch,
                }
            }
            RemoteMcpTransportKind::Sse => {
                let url = req
                    .url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        RemoteError::new(
                            RemoteErrorCode::BadRequest,
                            "url is required for SSE MCP servers",
                        )
                    })?
                    .to_string();

                let (headers, launch) = match existing.as_ref().map(|s| &s.transport) {
                    Some(McpTransportConfig::Sse {
                        headers, launch, ..
                    }) => (headers.clone(), launch.clone()),
                    _ => (Vec::new(), None),
                };

                McpTransportConfig::Sse {
                    url,
                    headers,
                    launch,
                }
            }
        };

        let candidate = McpServerConfig {
            id: existing_id.unwrap_or_else(|| McpServerId::new(generate_prefixed_id("mcp"))),
            name: req.name.trim().to_string(),
            scope,
            workspace_id: if scope == McpServerScope::Workspace {
                req.workspace_id
            } else {
                None
            },
            enabled: req
                .enabled
                .unwrap_or_else(|| existing.as_ref().is_none_or(|s| s.enabled)),
            updated_at_ms: now_ms(),
            transport,
        };

        let normalized = normalize_mcp_server(candidate)
            .map_err(|err| RemoteError::new(RemoteErrorCode::BadRequest, err.to_string()))?;
        let summary = summarize_mcp_server(&normalized);

        self.inner
            .runtime
            .commit_mcp_server_upsert(normalized, CommitMode::Await)
            .wait()
            .await
            .map_err(chat_err)?;

        to_json_value(summary)
    }

    pub(super) async fn rpc_mcp_server_delete(
        &self,
        server_id: McpServerId,
    ) -> Result<Value, RemoteError> {
        self.inner
            .runtime
            .commit_mcp_server_delete(&server_id, CommitMode::Await)
            .wait()
            .await
            .map_err(chat_err)?;

        ok_response()
    }

    pub(super) async fn rpc_workbench_diagnostics(&self) -> Result<Value, RemoteError> {
        let cfg = self.load_stored_config().await;
        let cipher = Arc::clone(self.inner.runtime.cipher());
        let connected_device_count = self.inner.clients.lock().len() as u32;
        let (_, bots) = self.list_remote_bots();

        let (
            workspace_count,
            active_chat_count,
            total_chat_count,
            provider_count,
            mcp_server_count,
            paired_device_count,
            search_backfill_pending,
        ) = self
            .inner
            .runtime
            .db()
            .read(move |db| {
                let ws = db.list_workspaces()?.len() as u32;

                let all_chats = db.list_chats(&ChatListFilter {
                    include_archived: true,
                    include_bot_homes: true,
                    ..ChatListFilter::default()
                })?;

                let active_chats = all_chats
                    .iter()
                    .filter(|c| c.lifecycle == ChatLifecycle::Open && !c.hibernated)
                    .count() as u32;
                let total_chats = all_chats.len() as u32;
                let providers = db.list_providers_redacted()?.len() as u32;
                let mcps = db.list_mcp_servers(&cipher)?.len() as u32;
                let peers = db.list_remote_paired_devices()?.len() as u32;
                let backfill = db.is_search_index_backfill_pending()?;

                Ok((
                    ws,
                    active_chats,
                    total_chats,
                    providers,
                    mcps,
                    peers,
                    backfill,
                ))
            })
            .await
            .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

        to_json_value(RemoteWorkbenchDiagnosticsPayload {
            host_id: self.host_id(),
            host_name: cfg.device_name,
            platform: current_platform(),
            app_version: self.inner.app_version.clone(),
            protocol_version: REMOTE_PROTOCOL_MAJOR,
            workspace_count,
            active_chat_count,
            total_chat_count,
            provider_count,
            mcp_server_count,
            bot_count: bots.len() as u32,
            paired_device_count,
            connected_device_count,
            search_backfill_pending,
            collected_at_ms: now_ms(),
        })
    }

    pub(super) async fn rpc_remote_peers_list(&self) -> Result<Value, RemoteError> {
        let records = self
            .inner
            .runtime
            .db()
            .read(|db| db.list_remote_paired_devices())
            .await
            .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

        let connected_paths: HashMap<DeviceId, RemoteConnectionPath> = {
            let clients = self.inner.clients.lock();

            clients
                .iter()
                .filter_map(|(id, list)| {
                    if list.is_empty() {
                        return None;
                    }

                    let path = if list.iter().any(|c| c.path == RemoteConnectionPath::Lan) {
                        RemoteConnectionPath::Lan
                    } else {
                        RemoteConnectionPath::Relay
                    };

                    Some((id.clone(), path))
                })
                .collect()
        };

        let peers: Vec<RemotePairedPeerSummary> = records
            .into_iter()
            .map(|rec| {
                let path = connected_paths.get(&rec.device_id).copied();

                RemotePairedPeerSummary {
                    device_id: rec.device_id,
                    device_name: rec.name,
                    platform: rec.platform,
                    app_version: rec.app_version,
                    scopes: rec.scopes,
                    connected: path.is_some(),
                    connection_path: path,
                    paired_at_ms: rec.paired_at_ms,
                    last_seen_at_ms: rec.last_seen_at_ms,
                }
            })
            .collect();

        to_json_value(peers)
    }

    pub(super) async fn rpc_remote_peer_set_scopes(
        &self,
        device_id: DeviceId,
        scopes: RemoteCapabilityScopes,
    ) -> Result<Value, RemoteError> {
        let updated = self
            .set_device_scopes(&device_id, scopes)
            .await
            .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

        if !updated {
            return Err(RemoteError::new(
                RemoteErrorCode::NotFound,
                "Paired device not found",
            ));
        }

        ok_response()
    }

    pub(super) async fn rpc_remote_peer_revoke(
        &self,
        device_id: DeviceId,
    ) -> Result<Value, RemoteError> {
        let revoked = self
            .revoke_device(&device_id)
            .await
            .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

        if !revoked {
            return Err(RemoteError::new(
                RemoteErrorCode::NotFound,
                "Paired device not found",
            ));
        }

        ok_response()
    }
}
